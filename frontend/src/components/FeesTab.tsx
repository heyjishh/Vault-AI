import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Download, Pencil, Plus, Trash2 } from 'lucide-react'
import { clientsApi, feesApi, spacesApi } from '../api/client'
import type { ClientPayment, FeeEntry, InvoiceView, MatterDetail, Space } from '../api/types'
import { useAuth } from '../stores/auth'
import { useSession } from '../stores/session'
import { ConfirmDialog, EmptyState, Spinner } from './ui'
import {
  AssignSpacePrompt, ClosedNote, Field, cardCls, ghostBtn, iconBtn, inputCls,
  labelCls, useCaseAccess,
} from './CaseTabs'
import { istToUtc, istTodayKey, utcToIstInput } from '../lib/caseDates'
import {
  formatBps, formatPaise, hasFeeAccess, parsePercentToBps, parseRupeesToPaise,
} from '../lib/fees'

/** Fees tab per case + practice Outstanding view (Phase 3 Task 14).
 *  Fee data is owner / granted-editor only — viewer and ungranted
 *  editor get a plain no-access note and no fee query ever fires;
 *  the API gate is the authority. Money is exact paise, shown ₹.
 *  Closed cases: fee/invoice writes stop, payments still land. */

const KIND_LABEL: Record<string, string> = { fee: 'Fee', expense: 'Expense', time: 'Time' }
const STATUS_LABEL: Record<string, string> = {
  draft: 'Draft', sent: 'Sent', overdue: 'Overdue', paid: 'Paid', void: 'Void',
}
const fmtDateIst = (iso?: string | null) => iso
  ? new Date(iso).toLocaleDateString('en-IN', {
      timeZone: 'Asia/Kolkata', weekday: 'short', day: 'numeric', month: 'short', year: 'numeric',
    })
  : '—'
/** Paise -> plain rupees text for an amount input (parseable back). */
const rupeesText = (paise: number) => formatPaise(paise).replace('₹', '')

function NoFeeAccess() {
  return (
    <div className={cardCls}>
      <p className="text-[15px] font-medium">No fee access</p>
      <p className="text-[13.5px] text-stone-500 dark:text-stone-400 mt-1.5 leading-relaxed">
        Fees, invoices and payments are visible only to the Space owner
        and editors the owner has explicitly granted fee access. Ask the
        Space owner to grant it if you need to see or record fees.
      </p>
    </div>
  )
}

// Built fresh on open/reset so "today" is never stale overnight.
const emptyFee = () => ({
  kind: 'fee', amount: '', description: '', entry_date: istTodayKey(),
  billable: true, minutes: '', rate: '',
})
const emptyInvoice = { number: '', tax: '0', issued_on: '', due_on: '', client_id: '' }
const emptyPayment = () => ({ amount: '', paid_on: istTodayKey(), method: 'UPI', reference: '' })

export function FeesTab({ matter }: { matter: MatterDetail }) {
  const toast = useSession((s) => s.toast)
  const qc = useQueryClient()
  const myId = useAuth((s) => s.user?.id)
  const { members, role, closed, spacesLoading } = useCaseAccess(matter)
  const me = members.find((m) => m.user_id === myId)
  const feeAccess = hasFeeAccess(me)
  const canWrite = feeAccess && !closed

  const fees = useQuery({
    queryKey: ['case-fees', matter.id],
    queryFn: () => feesApi.list(matter.id),
    enabled: !!matter.space_id && feeAccess,
  })
  const invoices = useQuery({
    queryKey: ['case-invoices', matter.id],
    queryFn: () => feesApi.invoices(matter.id),
    enabled: !!matter.space_id && feeAccess,
  })
  const clients = useQuery({
    queryKey: ['clients', matter.space_id],
    queryFn: () => clientsApi.list(matter.space_id as string),
    enabled: !!matter.space_id && feeAccess && !matter.client_id,
  })

  const [feeForm, setFeeForm] = useState(emptyFee())
  const [editingFee, setEditingFee] = useState<FeeEntry | null>(null)
  const [addingFee, setAddingFee] = useState(false)
  const [deleteFee, setDeleteFee] = useState<FeeEntry | null>(null)
  const [invForm, setInvForm] = useState(emptyInvoice)
  const [invFeeIds, setInvFeeIds] = useState<string[]>([])
  const [editingInv, setEditingInv] = useState<InvoiceView | null>(null)
  const [addingInv, setAddingInv] = useState(false)
  const [deleteInv, setDeleteInv] = useState<InvoiceView | null>(null)
  const [voidInv, setVoidInv] = useState<InvoiceView | null>(null)
  const [payingInv, setPayingInv] = useState<InvoiceView | null>(null)
  const [payForm, setPayForm] = useState(emptyPayment())
  const [deletePayment, setDeletePayment] = useState<ClientPayment | null>(null)

  const invalidate = () => {
    for (const key of [
      ['case-fees', matter.id], ['case-invoices', matter.id], ['cases-outstanding'],
      ['matter-timeline', matter.id], ['clients'],
    ]) qc.invalidateQueries({ queryKey: key })
  }
  const fail = (e: unknown) => { invalidate(); toast('error', (e as Error).message) }
  const closeFee = () => { setFeeForm(emptyFee()); setEditingFee(null); setAddingFee(false) }
  const closeInv = () => {
    setInvForm(emptyInvoice); setInvFeeIds([]); setEditingInv(null); setAddingInv(false)
  }

  const saveFee = useMutation({
    mutationFn: () => {
      const base = {
        kind: feeForm.kind,
        description: feeForm.description.trim(),
        entry_date: istToUtc(feeForm.entry_date),
        billable: feeForm.billable,
      }
      const body = feeForm.kind === 'time'
        ? { ...base, minutes: Number(feeForm.minutes), rate_paise_per_hour: parseRupeesToPaise(feeForm.rate) ?? -1 }
        : { ...base, amount_paise: parseRupeesToPaise(feeForm.amount) ?? -1, minutes: null, rate_paise_per_hour: null }
      return editingFee
        ? feesApi.update(editingFee.id, { ...body, expected_updated_at: editingFee.updated_at })
        : feesApi.create(matter.id, body)
    },
    onSuccess: (saved) => {
      invalidate(); closeFee()
      toast('success', `Fee entry saved — ${formatPaise(saved.amount_paise)}`)
    },
    onError: fail,
  })
  const removeFee = useMutation({
    mutationFn: (f: FeeEntry) => feesApi.remove(f.id, f.updated_at),
    onSuccess: () => { invalidate(); setDeleteFee(null); toast('success', 'Fee entry deleted') },
    onError: fail,
  })
  const saveInvoice = useMutation({
    mutationFn: () => {
      const body = {
        number: invForm.number.trim(),
        fee_entry_ids: invFeeIds,
        tax_bps: parsePercentToBps(invForm.tax) ?? -1,
        issued_on: invForm.issued_on ? istToUtc(invForm.issued_on) : null,
        due_on: invForm.due_on ? istToUtc(invForm.due_on) : null,
        ...(!editingInv && !matter.client_id && invForm.client_id
          ? { client_id: invForm.client_id } : {}),
      }
      return editingInv
        ? feesApi.updateInvoice(editingInv.id, { ...body, expected_updated_at: editingInv.updated_at })
        : feesApi.createInvoice(matter.id, body)
    },
    onSuccess: (saved) => {
      invalidate(); closeInv()
      toast('success', `Invoice ${saved.number} saved — total ${formatPaise(saved.total_paise)}`)
    },
    onError: fail,
  })
  const invoiceAction = useMutation({
    mutationFn: ({ inv, status }: { inv: InvoiceView; status: string }) =>
      feesApi.updateInvoice(inv.id, { status, expected_updated_at: inv.updated_at }),
    onSuccess: (saved) => {
      invalidate(); setVoidInv(null)
      toast('success', `Invoice ${saved.number} ${STATUS_LABEL[saved.status]?.toLowerCase() ?? saved.status} — balance ${formatPaise(saved.balance_paise)}`)
    },
    onError: fail,
  })
  const removeInvoice = useMutation({
    mutationFn: (inv: InvoiceView) => feesApi.removeInvoice(inv.id, inv.updated_at),
    onSuccess: () => { invalidate(); setDeleteInv(null); toast('success', 'Invoice deleted — its fee entries are free to invoice again') },
    onError: fail,
  })
  const recordPayment = useMutation({
    mutationFn: (inv: InvoiceView) => feesApi.recordPayment(inv.id, {
      expected_updated_at: inv.updated_at,
      amount_paise: parseRupeesToPaise(payForm.amount) ?? -1,
      paid_on: istToUtc(payForm.paid_on),
      method: payForm.method,
      reference: payForm.reference.trim() || null,
    }),
    onSuccess: (saved) => {
      invalidate(); setPayingInv(null); setPayForm(emptyPayment())
      toast('success', saved.balance_paise === 0
        ? `Invoice ${saved.number} paid in full — ${formatPaise(saved.total_paise)}`
        : `Payment recorded — balance ${formatPaise(saved.balance_paise)}`)
    },
    onError: fail,
  })
  const removePayment = useMutation({
    mutationFn: (p: ClientPayment) => feesApi.removePayment(p.id, p.updated_at),
    onSuccess: (saved) => {
      invalidate(); setDeletePayment(null)
      toast('success', `Payment removed — invoice ${saved.number} balance ${formatPaise(saved.balance_paise)}`)
    },
    onError: fail,
  })
  const download = useMutation({
    mutationFn: ({ inv, format }: { inv: InvoiceView; format: 'pdf' | 'csv' }) =>
      feesApi.downloadInvoice(inv.id, format),
    onSuccess: (_d, { inv, format }) => toast('success', `Invoice ${inv.number} ${format.toUpperCase()} downloaded`),
    onError: (e) => toast('error', (e as Error).message),
  })
  const setGrant = useMutation({
    mutationFn: ({ userId, granted }: { userId: string; granted: boolean }) =>
      spacesApi.setFeeAccess(matter.space_id as string, userId, granted),
    onSuccess: (_d, { granted }) => {
      qc.invalidateQueries({ queryKey: ['spaces'] }); invalidate()
      toast('success', granted ? 'Fee access granted' : 'Fee access revoked')
    },
    onError: fail,
  })

  if (!matter.space_id) return <AssignSpacePrompt matter={matter} />
  if (spacesLoading) return <Spinner label="Loading fees…" />
  if (!feeAccess) return <NoFeeAccess />

  const feeRows = fees.data ?? []
  const invRows = invoices.data ?? []
  const invoiceNumber = new Map(invRows.map((i) => [i.id, i.number]))
  const uninvoicedBillable = feeRows.filter((f) => f.billable && !f.invoice_id)
  const selectableFees = editingInv
    ? feeRows.filter((f) => f.billable && (!f.invoice_id || f.invoice_id === editingInv.id))
    : uninvoicedBillable
  const selectedSubtotal = feeRows
    .filter((f) => invFeeIds.includes(f.id))
    .reduce((sum, f) => sum + f.amount_paise, 0)
  const outstandingPaise = invRows
    .filter((i) => i.status === 'sent' || i.status === 'overdue')
    .reduce((sum, i) => sum + i.balance_paise, 0)
  const paidPaise = invRows.reduce((sum, i) => sum + i.paid_paise, 0)
  const uninvoicedPaise = uninvoicedBillable.reduce((sum, f) => sum + f.amount_paise, 0)

  const feeAmountValid = feeForm.kind === 'time'
    ? /^\d+$/.test(feeForm.minutes) && Number(feeForm.minutes) > 0
      && (parseRupeesToPaise(feeForm.rate) ?? 0) > 0
    : parseRupeesToPaise(feeForm.amount) !== null
  const invoiceValid = invForm.number.trim() !== '' && invFeeIds.length > 0
    && parsePercentToBps(invForm.tax) !== null
    && (!!editingInv || !!matter.client_id || !!invForm.client_id)
  const paymentValid = (parseRupeesToPaise(payForm.amount) ?? 0) > 0 && !!payForm.paid_on

  const setFee = (k: keyof typeof feeForm) => (e: { target: { value: string } }) =>
    setFeeForm((f) => ({ ...f, [k]: e.target.value }))
  const setInv = (k: keyof typeof invForm) => (e: { target: { value: string } }) =>
    setInvForm((f) => ({ ...f, [k]: e.target.value }))
  const setPay = (k: keyof typeof payForm) => (e: { target: { value: string } }) =>
    setPayForm((f) => ({ ...f, [k]: e.target.value }))

  return (
    <div>
      {closed && <ClosedNote />}
      <div className="grid grid-cols-3 gap-3 mb-5">
        {[
          ['Uninvoiced billable', uninvoicedPaise],
          ['Outstanding', outstandingPaise],
          ['Paid', paidPaise],
        ].map(([label, paise]) => (
          <div key={label as string} className={cardCls}>
            <p className={labelCls}>{label}</p>
            <p className="text-[18px] font-medium tabular-nums mt-1">{formatPaise(paise as number)}</p>
          </div>
        ))}
      </div>

      {/* ------------------------------------------------ fee entries --- */}
      <h3 className="font-display text-lg tracking-tight">Fee entries</h3>
      <div className="mt-3">
        {fees.isLoading ? (
          <Spinner label="Loading fee entries…" />
        ) : fees.error ? (
          <EmptyState title="Fee entries unavailable" hint={(fees.error as Error).message} />
        ) : feeRows.length === 0 ? (
          <EmptyState title="No fee entries yet" hint="Add a fee, an expense, or time worked — amounts are recorded in exact paise." />
        ) : (
          <div className="space-y-2">
            {feeRows.map((f) => (
              <div key={f.id} className={`${cardCls} flex gap-3`}>
                <div className="min-w-0 flex-1">
                  <p className="text-[14px] font-medium">
                    {f.description || KIND_LABEL[f.kind] || f.kind}
                    <span className="ml-2 text-[11px] font-medium text-stone-400 dark:text-stone-500">
                      {KIND_LABEL[f.kind] ?? f.kind}
                      {!f.billable && ' · Non-billable'}
                      {f.invoice_id && ` · On invoice ${invoiceNumber.get(f.invoice_id) ?? ''} (locked)`}
                    </span>
                  </p>
                  <p className="text-[13px] text-stone-500 dark:text-stone-400 mt-0.5">
                    {fmtDateIst(f.entry_date)}
                    {f.kind === 'time' && f.minutes != null && f.rate_paise_per_hour != null
                      && ` · ${f.minutes} min @ ${formatPaise(f.rate_paise_per_hour)}/hr`}
                  </p>
                </div>
                <span className="text-[14px] font-medium tabular-nums shrink-0">{formatPaise(f.amount_paise)}</span>
                {canWrite && !f.invoice_id && (
                  <span className="flex items-start gap-1 shrink-0">
                    <button
                      title="Edit fee entry" className={iconBtn}
                      onClick={() => {
                        setEditingFee(f); setAddingFee(false)
                        setFeeForm({
                          kind: f.kind, amount: rupeesText(f.amount_paise),
                          description: f.description,
                          entry_date: utcToIstInput(f.entry_date, true),
                          billable: f.billable,
                          minutes: f.minutes != null ? String(f.minutes) : '',
                          rate: f.rate_paise_per_hour != null ? rupeesText(f.rate_paise_per_hour) : '',
                        })
                      }}
                    >
                      <Pencil size={14} />
                    </button>
                    <button title="Delete fee entry" className={`${iconBtn} hover:text-[#a02c2c]`} onClick={() => setDeleteFee(f)}>
                      <Trash2 size={14} />
                    </button>
                  </span>
                )}
              </div>
            ))}
          </div>
        )}
      </div>
      {canWrite && !addingFee && !editingFee && (
        <button onClick={() => { setAddingFee(true); setFeeForm(emptyFee()) }} className={`${ghostBtn} mt-4 flex items-center gap-1.5`}>
          <Plus size={13} /> Add fee entry
        </button>
      )}
      {canWrite && (addingFee || editingFee) && (
        <div className={`${cardCls} mt-4`}>
          <p className={labelCls}>{editingFee ? 'Edit fee entry' : 'Add fee entry'} — amount in ₹, stored exact to the paise</p>
          <div className="grid sm:grid-cols-2 gap-4 mt-3">
            <Field label="Kind">
              <select value={feeForm.kind} onChange={setFee('kind')} className={inputCls}>
                {Object.entries(KIND_LABEL).map(([v, label]) => <option key={v} value={v}>{label}</option>)}
              </select>
            </Field>
            {feeForm.kind === 'time' ? (
              <>
                <Field label="Minutes worked">
                  <input inputMode="numeric" value={feeForm.minutes} onChange={setFee('minutes')} className={inputCls} placeholder="e.g. 90" />
                </Field>
                <Field label="Rate (₹ per hour)">
                  <input inputMode="decimal" value={feeForm.rate} onChange={setFee('rate')} className={inputCls} placeholder="e.g. 5,000" />
                </Field>
              </>
            ) : (
              <Field label="Amount (₹)">
                <input inputMode="decimal" value={feeForm.amount} onChange={setFee('amount')} className={inputCls} placeholder="e.g. 1,500.00" />
                {feeForm.amount && parseRupeesToPaise(feeForm.amount) === null && (
                  <span className="block mt-1 text-[12px] text-[#a02c2c]">Enter an exact amount, at most 2 decimal places — it is never rounded.</span>
                )}
              </Field>
            )}
            <Field label="Description">
              <input value={feeForm.description} onChange={setFee('description')} className={inputCls} placeholder="e.g. Appearance, arguments" />
            </Field>
            <Field label="Date">
              <input type="date" value={feeForm.entry_date} onChange={setFee('entry_date')} className={inputCls} />
            </Field>
            <label className="flex items-center gap-2 text-[13.5px] self-end pb-2">
              <input
                type="checkbox" checked={feeForm.billable}
                onChange={(e) => setFeeForm((f) => ({ ...f, billable: e.target.checked }))}
              />
              Billable (can go on an invoice)
            </label>
          </div>
          <div className="flex gap-2 mt-4">
            <button
              onClick={() => saveFee.mutate()}
              disabled={saveFee.isPending || !feeAmountValid || !feeForm.entry_date}
              className="btn-brand rounded-lex text-ivory px-4 py-2 text-[14px] font-medium disabled:opacity-40 transition-colors"
            >
              {saveFee.isPending ? 'Saving…' : 'Save fee entry'}
            </button>
            <button onClick={closeFee} className={ghostBtn}>Cancel</button>
          </div>
        </div>
      )}

      {/* --------------------------------------------------- invoices --- */}
      <h3 className="font-display text-lg tracking-tight mt-8">Invoices</h3>
      <div className="mt-3">
        {invoices.isLoading ? (
          <Spinner label="Loading invoices…" />
        ) : invoices.error ? (
          <EmptyState title="Invoices unavailable" hint={(invoices.error as Error).message} />
        ) : invRows.length === 0 ? (
          <EmptyState title="No invoices yet" hint="Create one from uninvoiced billable fee entries." />
        ) : (
          <div className="space-y-2">
            {invRows.map((inv) => (
              <div key={inv.id} className={cardCls}>
                <div className="flex flex-wrap gap-3">
                  <div className="min-w-0 flex-1">
                    <p className="text-[14px] font-medium">
                      Invoice {inv.number}
                      <span className={`ml-2 text-[11px] font-medium ${inv.status === 'overdue' ? 'text-[#a02c2c]' : 'text-stone-400 dark:text-stone-500'}`}>
                        {STATUS_LABEL[inv.status] ?? inv.status}
                      </span>
                    </p>
                    <p className="text-[13px] text-stone-500 dark:text-stone-400 mt-0.5">
                      {inv.client_name ?? 'Client'}
                      {inv.issued_on && ` · Issued ${fmtDateIst(inv.issued_on)}`}
                      {inv.due_on && ` · Due ${fmtDateIst(inv.due_on)}`}
                    </p>
                    <p className="text-[13px] mt-1 tabular-nums">
                      Subtotal {formatPaise(inv.subtotal_paise)}
                      {inv.tax_bps > 0 && ` + tax ${formatBps(inv.tax_bps)} ${formatPaise(inv.tax_paise)}`}
                      {` = ${formatPaise(inv.total_paise)}`}
                      {inv.paid_paise > 0 && ` · Paid ${formatPaise(inv.paid_paise)}`}
                      {inv.balance_paise > 0 && inv.status !== 'draft' && inv.status !== 'void'
                        && ` · Balance ${formatPaise(inv.balance_paise)}`}
                    </p>
                  </div>
                  <span className="text-[15px] font-medium tabular-nums shrink-0">{formatPaise(inv.total_paise)}</span>
                </div>
                {(inv.snapshot_lines?.length ?? 0) > 0 && (
                  <div className="mt-2 space-y-1">
                    {inv.snapshot_lines!.map((l) => (
                      <p key={l.fee_entry_id} className="text-[13px] text-stone-500 dark:text-stone-400">
                        {l.description || l.kind} · {fmtDateIst(l.entry_date)} · {formatPaise(l.amount_paise)}
                      </p>
                    ))}
                  </div>
                )}
                {inv.payments.length > 0 && (
                  <div className="mt-2 space-y-1">
                    {inv.payments.map((p) => (
                      <p key={p.id} className="text-[13px] text-stone-500 dark:text-stone-400 flex items-center gap-2">
                        <span>
                          Paid {formatPaise(p.amount_paise)} on {fmtDateIst(p.paid_on)}
                          {p.method && ` via ${p.method}`}
                          {p.reference && ` (${p.reference})`}
                        </span>
                        {feeAccess && (
                          <button
                            title="Delete payment" className={`${iconBtn} hover:text-[#a02c2c]`}
                            onClick={() => setDeletePayment(p)}
                          >
                            <Trash2 size={13} />
                          </button>
                        )}
                      </p>
                    ))}
                  </div>
                )}
                <div className="flex flex-wrap gap-2 mt-3">
                  {canWrite && inv.status === 'draft' && (
                    <>
                      <button
                        className={ghostBtn} disabled={invoiceAction.isPending}
                        onClick={() => invoiceAction.mutate({ inv, status: 'sent' })}
                      >
                        Send invoice
                      </button>
                      <button
                        className={ghostBtn}
                        onClick={() => {
                          setEditingInv(inv); setAddingInv(false)
                          setInvFeeIds(inv.fee_entry_ids)
                          setInvForm({
                            number: inv.number,
                            tax: formatBps(inv.tax_bps).replace('%', ''),
                            issued_on: inv.issued_on ? utcToIstInput(inv.issued_on, true) : '',
                            due_on: inv.due_on ? utcToIstInput(inv.due_on, true) : '',
                            client_id: inv.client_id,
                          })
                        }}
                      >
                        Edit draft
                      </button>
                      <button className={`${ghostBtn} hover:text-[#a02c2c]`} onClick={() => setDeleteInv(inv)}>
                        Delete draft
                      </button>
                    </>
                  )}
                  {feeAccess && (inv.status === 'sent' || inv.status === 'overdue') && (
                    <button
                      className={ghostBtn}
                      onClick={() => {
                        setPayingInv(inv)
                        setPayForm({ ...emptyPayment(), amount: rupeesText(inv.balance_paise) })
                      }}
                    >
                      Record payment
                    </button>
                  )}
                  {canWrite && (inv.status === 'draft' || inv.status === 'sent' || inv.status === 'overdue')
                    && inv.paid_paise === 0 && (
                    <button
                      className={ghostBtn} disabled={invoiceAction.isPending}
                      onClick={() => setVoidInv(inv)}
                    >
                      Void
                    </button>
                  )}
                  {canWrite && inv.status === 'void' && (
                    <button className={`${ghostBtn} hover:text-[#a02c2c]`} onClick={() => setDeleteInv(inv)}>
                      Delete void invoice
                    </button>
                  )}
                  <button
                    className={`${ghostBtn} flex items-center gap-1.5`} disabled={download.isPending}
                    onClick={() => download.mutate({ inv, format: 'pdf' })}
                  >
                    <Download size={13} /> PDF
                  </button>
                  <button
                    className={`${ghostBtn} flex items-center gap-1.5`} disabled={download.isPending}
                    onClick={() => download.mutate({ inv, format: 'csv' })}
                  >
                    <Download size={13} /> CSV
                  </button>
                </div>
                {payingInv?.id === inv.id && (
                  <div className="mt-4 border-t border-stone-100 dark:border-white/10 pt-4">
                    <p className={labelCls}>
                      Record payment — balance {formatPaise(inv.balance_paise)}; partial is fine, overpayment is refused
                    </p>
                    <div className="grid sm:grid-cols-2 gap-4 mt-3">
                      <Field label="Amount (₹)">
                        <input inputMode="decimal" value={payForm.amount} onChange={setPay('amount')} className={inputCls} />
                      </Field>
                      <Field label="Paid on">
                        <input type="date" value={payForm.paid_on} onChange={setPay('paid_on')} className={inputCls} />
                      </Field>
                      <Field label="Method">
                        <select value={payForm.method} onChange={setPay('method')} className={inputCls}>
                          {['UPI', 'Bank transfer', 'Cash', 'Cheque', 'Card', 'Other'].map((m) => (
                            <option key={m} value={m}>{m}</option>
                          ))}
                        </select>
                      </Field>
                      <Field label="Reference (optional)">
                        <input value={payForm.reference} onChange={setPay('reference')} className={inputCls} placeholder="e.g. UTR / cheque no." />
                      </Field>
                    </div>
                    <div className="flex gap-2 mt-4">
                      <button
                        onClick={() => recordPayment.mutate(inv)}
                        disabled={recordPayment.isPending || !paymentValid}
                        className="btn-brand rounded-lex text-ivory px-4 py-2 text-[14px] font-medium disabled:opacity-40 transition-colors"
                      >
                        {recordPayment.isPending ? 'Recording…' : 'Record payment'}
                      </button>
                      <button onClick={() => setPayingInv(null)} className={ghostBtn}>Cancel</button>
                    </div>
                  </div>
                )}
              </div>
            ))}
          </div>
        )}
      </div>
      {canWrite && !addingInv && !editingInv && (
        <button
          onClick={() => { setAddingInv(true); setInvForm(emptyInvoice); setInvFeeIds(uninvoicedBillable.map((f) => f.id)) }}
          disabled={uninvoicedBillable.length === 0}
          className={`${ghostBtn} mt-4 flex items-center gap-1.5`}
          title={uninvoicedBillable.length === 0 ? 'Add a billable fee entry first' : undefined}
        >
          <Plus size={13} /> Create invoice
        </button>
      )}
      {canWrite && (addingInv || editingInv) && (
        <div className={`${cardCls} mt-4`}>
          <p className={labelCls}>{editingInv ? `Edit draft invoice ${editingInv.number}` : 'Create invoice'} — totals derive from the selected fee entries</p>
          <div className="grid sm:grid-cols-2 gap-4 mt-3">
            <Field label="Invoice number">
              <input value={invForm.number} onChange={setInv('number')} className={inputCls} placeholder="e.g. INV-2027-01" />
            </Field>
            {!editingInv && (matter.client_id ? (
              <Field label="Client">
                <input value={matter.client || 'Linked client'} disabled className={inputCls} />
              </Field>
            ) : (
              <Field label="Client">
                <select value={invForm.client_id} onChange={setInv('client_id')} className={inputCls}>
                  <option value="">Choose a client…</option>
                  {(clients.data ?? []).map((c) => <option key={c.id} value={c.id}>{c.name}</option>)}
                </select>
                {clients.data && clients.data.length === 0 && (
                  <span className="block mt-1 text-[12px] text-stone-500 dark:text-stone-400">
                    No clients in this Space yet — add one in Case Management → Clients first.
                  </span>
                )}
              </Field>
            ))}
            <Field label="Tax % (e.g. 18 for GST)">
              <input inputMode="decimal" value={invForm.tax} onChange={setInv('tax')} className={inputCls} />
            </Field>
            <Field label="Issued on (optional)">
              <input type="date" value={invForm.issued_on} onChange={setInv('issued_on')} className={inputCls} />
            </Field>
            <Field label="Due on (optional)">
              <input type="date" value={invForm.due_on} onChange={setInv('due_on')} className={inputCls} />
            </Field>
          </div>
          <p className={`${labelCls} mt-4 block`}>Fee entries on this invoice</p>
          <div className="mt-2 space-y-1.5">
            {selectableFees.map((f) => (
              <label key={f.id} className="flex items-center gap-2 text-[13.5px]">
                <input
                  type="checkbox" checked={invFeeIds.includes(f.id)}
                  onChange={(e) => setInvFeeIds((ids) => e.target.checked
                    ? [...ids, f.id] : ids.filter((id) => id !== f.id))}
                />
                <span className="flex-1 min-w-0 truncate">
                  {f.description || KIND_LABEL[f.kind]} · {fmtDateIst(f.entry_date)}
                </span>
                <span className="tabular-nums">{formatPaise(f.amount_paise)}</span>
              </label>
            ))}
            {selectableFees.length === 0 && (
              <p className="text-[13px] text-stone-500 dark:text-stone-400">No uninvoiced billable fee entries.</p>
            )}
          </div>
          <p className="text-[13.5px] mt-3 tabular-nums">
            Subtotal {formatPaise(selectedSubtotal)}
            {parsePercentToBps(invForm.tax) !== null && (parsePercentToBps(invForm.tax) ?? 0) > 0
              && ` + tax ${formatBps(parsePercentToBps(invForm.tax) as number)}`}
          </p>
          <div className="flex gap-2 mt-4">
            <button
              onClick={() => saveInvoice.mutate()}
              disabled={saveInvoice.isPending || !invoiceValid}
              className="btn-brand rounded-lex text-ivory px-4 py-2 text-[14px] font-medium disabled:opacity-40 transition-colors"
            >
              {saveInvoice.isPending ? 'Saving…' : editingInv ? 'Save draft' : 'Create draft invoice'}
            </button>
            <button onClick={closeInv} className={ghostBtn}>Cancel</button>
          </div>
        </div>
      )}

      {/* ------------------------------------------- grant management --- */}
      {role === 'owner' && (
        <>
          <h3 className="font-display text-lg tracking-tight mt-8">Fee access</h3>
          <p className="text-[13px] text-stone-500 dark:text-stone-400 mt-1">
            Only you (the Space owner) and editors you grant here can see or
            record fees, invoices and payments. Viewers cannot be granted.
          </p>
          <div className="space-y-2 mt-3">
            {members.map((m) => (
              <div key={m.user_id} className={`${cardCls} flex items-center gap-3`}>
                <div className="min-w-0 flex-1">
                  <p className="text-[14px] font-medium truncate">{m.email}</p>
                  <p className="text-[12.5px] text-stone-500 dark:text-stone-400 capitalize">
                    {m.role}
                    {m.role === 'owner' && ' · fee access by default'}
                    {m.role === 'editor' && (m.fee_access ? ' · fee access granted' : ' · no fee access')}
                    {m.role === 'viewer' && ' · cannot be granted fee access'}
                  </p>
                </div>
                {m.role === 'editor' && (
                  <button
                    className={ghostBtn} disabled={setGrant.isPending}
                    onClick={() => setGrant.mutate({ userId: m.user_id, granted: !m.fee_access })}
                  >
                    {m.fee_access ? 'Revoke fee access' : 'Grant fee access'}
                  </button>
                )}
              </div>
            ))}
          </div>
        </>
      )}

      {deleteFee && (
        <ConfirmDialog
          title="Delete this fee entry permanently?"
          body={`${deleteFee.description || KIND_LABEL[deleteFee.kind]} — ${formatPaise(deleteFee.amount_paise)} will be removed for good.`}
          busy={removeFee.isPending}
          onConfirm={() => removeFee.mutate(deleteFee)}
          onCancel={() => setDeleteFee(null)}
        />
      )}
      {voidInv && (
        <ConfirmDialog
          title="Void this invoice?"
          body={`Invoice ${voidInv.number} (${formatPaise(voidInv.total_paise)}) will be voided and its fee entries released to invoice again. A void invoice can then be deleted.`}
          busy={invoiceAction.isPending}
          onConfirm={() => invoiceAction.mutate({ inv: voidInv, status: 'void' })}
          onCancel={() => setVoidInv(null)}
        />
      )}
      {deleteInv && (
        <ConfirmDialog
          title={`Delete this ${deleteInv.status} invoice permanently?`}
          body={`Invoice ${deleteInv.number} (${formatPaise(deleteInv.total_paise)}) will be removed; its fee entries become free to invoice again and the client/workspace are unlocked for deletion. The audit record is kept.`}
          busy={removeInvoice.isPending}
          onConfirm={() => removeInvoice.mutate(deleteInv)}
          onCancel={() => setDeleteInv(null)}
        />
      )}
      {deletePayment && (
        <ConfirmDialog
          title="Delete this payment permanently?"
          body={`The ${formatPaise(deletePayment.amount_paise)} payment on ${fmtDateIst(deletePayment.paid_on)} will be removed; a paid invoice reopens with its balance due again.`}
          busy={removePayment.isPending}
          onConfirm={() => removePayment.mutate(deletePayment)}
          onCancel={() => setDeletePayment(null)}
        />
      )}
    </div>
  )
}

/** Practice-wide outstanding: sent/overdue invoices with a balance,
 *  only in Spaces where the caller has fee access. No fee access
 *  anywhere = plain no-access, never an empty-looking ledger. */
export function OutstandingTab({ spaces, spacesLoading, open }: {
  spaces: Space[]; spacesLoading?: boolean; open: (id: string) => void
}) {
  const myId = useAuth((s) => s.user?.id)
  const [spaceId, setSpaceId] = useState('')
  const feeSpaces = spaces.filter((s) =>
    hasFeeAccess(s.members.find((m) => m.user_id === myId)))
  const outstanding = useQuery({
    queryKey: ['cases-outstanding', spaceId],
    queryFn: () => feesApi.outstanding(spaceId || undefined),
    enabled: feeSpaces.length > 0,
  })
  const rows = outstanding.data?.invoices ?? []
  return (
    <div className="mt-6">
      <div className="flex items-center gap-2 flex-wrap">
        <h2 className="font-display text-xl tracking-tight mr-2">Outstanding</h2>
        {feeSpaces.length > 1 && (
          <select
            value={spaceId} onChange={(e) => setSpaceId(e.target.value)}
            className="rounded-lex border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] px-2.5 py-1.5 text-[13px] outline-none focus:border-stone-400"
            aria-label="Filter outstanding by Space"
          >
            <option value="">All my Spaces</option>
            {feeSpaces.map((sp) => <option key={sp.id} value={sp.id}>{sp.name}</option>)}
          </select>
        )}
      </div>
      <p className="text-[13px] text-stone-500 dark:text-stone-400 mt-1">
        Sent invoices still owed, oldest due first — only in Spaces where
        you have fee access.
      </p>
      <div className="mt-4">
        {spacesLoading ? (
          <Spinner label="Loading outstanding…" />
        ) : feeSpaces.length === 0 ? (
          <NoFeeAccess />
        ) : outstanding.isLoading ? (
          <Spinner label="Loading outstanding…" />
        ) : outstanding.error ? (
          <EmptyState title="Outstanding unavailable" hint={(outstanding.error as Error).message} />
        ) : rows.length === 0 ? (
          <EmptyState title="Nothing outstanding" hint="Sent invoices with a balance due will appear here." />
        ) : (
          <>
            <div className="grid grid-cols-2 gap-3 mb-4">
              <div className={cardCls}>
                <p className={labelCls}>Total outstanding</p>
                <p className="text-[18px] font-medium tabular-nums mt-1">
                  {formatPaise(outstanding.data?.total_outstanding_paise ?? 0)}
                </p>
              </div>
              <div className={cardCls}>
                <p className={labelCls}>Overdue ({outstanding.data?.overdue_count ?? 0})</p>
                <p className="text-[18px] font-medium tabular-nums mt-1 text-[#a02c2c]">
                  {formatPaise(outstanding.data?.overdue_paise ?? 0)}
                </p>
              </div>
            </div>
            <div className="rounded-lex-lg border border-stone-200 dark:border-white/10 bg-white dark:bg-[#0a1a12] overflow-x-auto">
              <table className="w-full text-[13.5px]">
                <thead>
                  <tr className="text-left text-meta text-stone-500 dark:text-stone-400 border-b border-stone-200 dark:border-white/10">
                    <th className="px-5 py-3 font-medium">Invoice</th>
                    <th className="px-5 py-3 font-medium">Client</th>
                    <th className="px-5 py-3 font-medium">Case</th>
                    <th className="px-5 py-3 font-medium">Due</th>
                    <th className="px-5 py-3 font-medium">Status</th>
                    <th className="px-5 py-3 font-medium">Balance</th>
                  </tr>
                </thead>
                <tbody>
                  {rows.map((inv) => (
                    <tr key={inv.id} className="border-b border-stone-100 dark:border-white/10 last:border-0">
                      <td className="px-5 py-3 font-medium">{inv.number}</td>
                      <td className="px-5 py-3">{inv.client_name ?? '—'}</td>
                      <td className="px-5 py-3">
                        {inv.matter_id ? (
                          <button className="hover:underline text-left" onClick={() => open(inv.matter_id as string)}>
                            {inv.matter_title ?? 'Open case'}
                          </button>
                        ) : '—'}
                      </td>
                      <td className="px-5 py-3">{fmtDateIst(inv.due_on)}</td>
                      <td className={`px-5 py-3 ${inv.status === 'overdue' ? 'text-[#a02c2c] font-medium' : ''}`}>
                        {STATUS_LABEL[inv.status] ?? inv.status}
                      </td>
                      <td className="px-5 py-3 tabular-nums font-medium">{formatPaise(inv.balance_paise)}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </>
        )}
      </div>
    </div>
  )
}
