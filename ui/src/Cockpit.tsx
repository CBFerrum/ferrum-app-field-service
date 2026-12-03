// A work order, whole, for the office: where it is on its way, how its service level stands, who
// and where it is for, what was done on which visits, what it cost against what it bills, and the
// invoice. Only the steps the job can take are offered. The checklist, parts, time and sign-off are
// the same ones the technician fills in.

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { type FormEvent, useCallback, useState } from "react";
import { Link, useNavigate } from "react-router";
import { api, docPath, formatDecimal, formatDate, newKey, t as tr, isolate } from "@ferrum/client";
import { Alert, Badge, Button, confirmDialog, Dialog, Field, Icon, ListSkeleton, statusTone, TabPanel, Tabs, toast, useLiveEntity } from "@ferrum/kit";
import { can, CollabPanel, type EntityMeta, LinkTitle, RecordFields, useMetaIndex } from "@ferrum/records";
import { reason } from "./api";
import { billed, costs, history, hoursText, type InvoiceItem, margin, steps } from "./job";
import { Payment, Refusals, type View } from "./JobSheet";
import { Photos, Signoff } from "./Proof";
import { Checklist, Expenses, Parts, Tasks, Time } from "./Sections";
import { slaChip, slaClocks } from "./sla";
import { INVOICE_TONE, priorityTone, tone } from "./status";
import { clock, dayLabel, dayOf, stamp } from "./time";

const text = (v: unknown) => (typeof v === "string" && v.trim() ? v.trim() : null);

interface VisitRow {
  id: string;
  number?: string | null;
  status?: string | null;
  scheduled_start?: string | null;
  scheduled_end?: string | null;
  actual_start?: string | null;
  actual_end?: string | null;
}

function CancelDialog({ onClose, onCancel }: { onClose: () => void; onCancel: (why: string) => Promise<void> }) {
  const [why, setWhy] = useState("");
  const [busy, setBusy] = useState(false);
  const submit = async (e: FormEvent) => {
    e.preventDefault();
    setBusy(true);
    await onCancel(why.trim());
    setBusy(false);
  };
  return (
    <Dialog open onClose={onClose} title={tr("Cancel this work order?")}>
      <form className="stack" onSubmit={submit}>
        <p className="muted">{tr("Its open visits are cancelled and the technicians' time is freed. A cancelled work order is final: new work needs a new one.")}</p>
        <Field label={tr("Why")} htmlFor="cancel-why" hint={tr("Kept on the work order.")}>
          <textarea id="cancel-why" className="textarea" rows={3} maxLength={2000} value={why} onChange={(e) => setWhy(e.target.value)} />
        </Field>
        <div className="row" style={{ justifyContent: "flex-end" }}>
          <Button onClick={onClose}>{tr("Keep it")}</Button>
          <Button type="submit" variant="danger" loading={busy}>
            {tr("Cancel the work order")}
          </Button>
        </div>
      </form>
    </Dialog>
  );
}

/** Why a job waits (the server's reasons for a hold). */
const HOLD_REASONS = ["Waiting for Customer", "Waiting for Parts", "Other"];

/** What putting a job on hold sends: the reason, and the note when there is one. */
export function holdBody(reason: string, note: string): { reason: string; note?: string } {
  const n = note.trim();
  return n ? { reason, note: n } : { reason };
}

/** Puts the job on hold; the server's words when it refuses (a technician may not), else null. */
export async function holdJob(v: View, reason: string, note: string): Promise<string | null> {
  const out = await v.run("hold", holdBody(reason, note));
  if (out.ok) return null;
  v.setRefused(out.fields);
  return out.message ?? tr("That did not work.");
}

/** One key for one dialog: every try of the same request sends it, so the server does it once. */
export function onceKey(make: () => string = newKey): () => string {
  let key: string | null = null;
  return () => (key ??= make());
}

export const followUpMade = (number: string) => tr("Follow-up {number} is created.", { number });

function HoldDialog({ onClose, onHold }: { onClose: () => void; onHold: (reason: string, note: string) => Promise<void> }) {
  const [why, setWhy] = useState(HOLD_REASONS[0]);
  const [note, setNote] = useState("");
  const [busy, setBusy] = useState(false);
  const submit = async (e: FormEvent) => {
    e.preventDefault();
    setBusy(true);
    await onHold(why, note);
    setBusy(false);
  };
  return (
    <Dialog open onClose={onClose} title={tr("Put on hold")}>
      <form className="stack" onSubmit={submit}>
        <Field label={tr("Reason")} htmlFor="hold-why" required>
          <select id="hold-why" className="select" value={why} onChange={(e) => setWhy(e.target.value)}>
            {HOLD_REASONS.map((r) => (
              <option key={r} value={r}>
                {tr(r)}
              </option>
            ))}
          </select>
        </Field>
        <Field label={tr("Note")} htmlFor="hold-note">
          <input id="hold-note" className="input" maxLength={300} value={note} onChange={(e) => setNote(e.target.value)} />
        </Field>
        <div className="row" style={{ justifyContent: "flex-end" }}>
          <Button onClick={onClose}>{tr("Cancel")}</Button>
          <Button type="submit" variant="primary" loading={busy}>
            {tr("Put on hold")}
          </Button>
        </div>
      </form>
    </Dialog>
  );
}

function FollowUpDialog({ id, office, onClose }: { id: string; office: boolean; onClose: () => void }) {
  const [what, setWhat] = useState("");
  const [workType, setWorkType] = useState("");
  const [priority, setPriority] = useState("");
  const [busy, setBusy] = useState(false);
  // Made when the dialog opens and sent with every try: one follow-up however often it is pressed.
  const [key] = useState(() => onceKey());
  const navigate = useNavigate();
  const submit = async (e: FormEvent) => {
    e.preventDefault();
    if (!what.trim()) return;
    setBusy(true);
    try {
      const made = await api.post<{ id: string; number?: string | null }>(
        docPath("ServiceWorkOrder", id, "actions", "create_follow_up"),
        { description: what.trim(), work_type: workType || undefined, priority: priority || undefined },
        { idempotencyKey: key() },
      );
      // A technician does not see a job until it is planned with them: the number is what they get.
      toast(followUpMade(made.number ?? ""), "success", office ? { action: { label: tr("Open"), onSelect: () => void navigate(`/w/${made.id}`) } } : {});
      onClose();
    } catch (err) {
      toast(reason(err), "error");
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog open onClose={onClose} title={tr("Create a follow-up")}>
      <form className="stack" onSubmit={submit}>
        <Field label={tr("What is to be done")} htmlFor="fu-what" required>
          <textarea id="fu-what" className="textarea" rows={3} maxLength={20000} value={what} onChange={(e) => setWhat(e.target.value)} />
        </Field>
        <Field label={tr("Work type")} htmlFor="fu-type">
          <select id="fu-type" className="select" value={workType} onChange={(e) => setWorkType(e.target.value)}>
            <option value="">{tr("As this job")}</option>
            {["Repair", "Installation", "Maintenance", "Inspection"].map((w) => (
              <option key={w} value={w}>
                {tr(w)}
              </option>
            ))}
          </select>
        </Field>
        <Field label={tr("Priority")} htmlFor="fu-priority">
          <select id="fu-priority" className="select" value={priority} onChange={(e) => setPriority(e.target.value)}>
            <option value="">{tr("As this job")}</option>
            {["Low", "Medium", "High", "Urgent"].map((p) => (
              <option key={p} value={p}>
                {tr(p)}
              </option>
            ))}
          </select>
        </Field>
        <div className="row" style={{ justifyContent: "flex-end" }}>
          <Button onClick={onClose}>{tr("Cancel")}</Button>
          <Button type="submit" variant="primary" loading={busy} disabled={!what.trim()}>
            {tr("Create a follow-up")}
          </Button>
        </div>
      </form>
    </Dialog>
  );
}

interface HoldRow {
  reason?: string | null;
  note?: string | null;
  from_time?: string | null;
  to_time?: string | null;
}

export function Cockpit({ v, meta }: { v: View; meta: EntityMeta }) {
  const { ctx } = v;
  const { doc, id, zone } = ctx;
  const qc = useQueryClient();
  const index = useMetaIndex().data;
  const [tab, setTab] = useState<"job" | "discussion">("job");
  const [cancelling, setCancelling] = useState(false);
  const [holding, setHolding] = useState(false);
  const [following, setFollowing] = useState(false);
  const [busy, setBusy] = useState<string | null>(null);
  const [link, setLink] = useState<string | null>(null);
  const status = String(doc.status ?? "");
  const submitted = Number(doc.docstatus ?? 0) === 1;
  const cancelled = status === "Cancelled";
  const canWrite = can(meta.permissions, "write");
  const canInvoice = index?.entities.find((e) => e.name === "SalesInvoice")?.permissions.create !== "none" && !!index?.entities.some((e) => e.name === "SalesInvoice");
  const equipmentId = text(doc.equipment);
  const invoiceId = text(doc.sales_invoice);
  const requestId = text(doc.service_request);
  const titles = (doc._titles ?? {}) as Record<string, string>;

  const visits = useQuery({
    queryKey: ["fs", "visits", id],
    queryFn: ({ signal }) =>
      api
        .get<{ rows: VisitRow[] }>("/api/v1/ServiceAppointment", { filters: JSON.stringify([["work_order", "=", id]]), fields: "number,status,scheduled_start,scheduled_end,actual_start,actual_end", sort: "scheduled_start asc", limit: 50 }, signal)
        .then((r) => r.rows),
  });
  useLiveEntity("ServiceAppointment", useCallback(() => void qc.invalidateQueries({ queryKey: ["fs", "visits", id] }), [qc, id]));
  const equipment = useQuery({
    queryKey: ["fs", "equipment", equipmentId],
    enabled: !!equipmentId,
    staleTime: 60_000,
    queryFn: ({ signal }) => api.get<Record<string, unknown>>(docPath("CustomerEquipment", equipmentId!), { titles: false }, signal),
  });
  const earlier = useQuery({
    queryKey: ["fs", "earlier", equipmentId, id],
    enabled: !!equipmentId,
    staleTime: 60_000,
    queryFn: ({ signal }) =>
      api
        .get<{ rows: Record<string, unknown>[] }>(
          "/api/v1/ServiceWorkOrder",
          { filters: JSON.stringify([["equipment", "=", equipmentId], ["id", "!=", id]]), fields: "number,work_type,status,reported_at,completed_at,description", sort: "reported_at desc", limit: 5 },
          signal,
        )
        .then((r) => r.rows),
  });
  const invoice = useQuery({
    queryKey: ["fs", "invoice", invoiceId],
    enabled: !!invoiceId,
    staleTime: 30_000,
    retry: false,
    queryFn: ({ signal }) => api.get<Record<string, unknown>>(docPath("SalesInvoice", invoiceId!), { titles: true }, signal),
  });

  const sla = slaChip({ ...doc } as Parameters<typeof slaChip>[0], v.now, zone);
  const clocks = slaClocks({ ...doc } as Parameters<typeof slaClocks>[0], v.now);
  const { steps: stages } = steps(status);
  const money = costs(doc as Parameters<typeof costs>[0]);
  const items = (Array.isArray(invoice.data?.items) ? invoice.data!.items : []) as InvoiceItem[];
  const lines = billed(items);
  const billedTotal = text(invoice.data?.net_total) ?? text(invoice.data?.grand_total);
  const difference = margin(billedTotal, money.cost);
  const events = history(doc as Parameters<typeof history>[0]);
  const day = text(doc.scheduled_start) ? dayOf(Date.parse(String(doc.scheduled_start)), zone) : text(doc.preferred_start) ? dayOf(Date.parse(String(doc.preferred_start)), zone) : "";
  const board = `/dispatch?job=${id}${day ? `&day=${day}` : ""}`;

  const act = async (action: string, done: string, body?: unknown) => {
    setBusy(action);
    const out = await v.run(action, body);
    setBusy(null);
    if (!out.ok) {
      v.setRefused(out.fields);
      toast(out.message ?? tr("That did not work."), "error");
      return false;
    }
    v.setRefused([]);
    toast(done);
    return true;
  };
  const complete = async () => {
    const ok = await confirmDialog({ title: tr("Complete this work order?"), message: tr("The parts leave stock and the work order is locked."), confirmLabel: tr("Complete") });
    if (ok) await act("complete", tr("The work order is completed."));
  };
  const onHold = doc.on_hold === true;
  const openHold = onHold ? (Array.isArray(doc.holds) ? (doc.holds as HoldRow[]) : []).find((h) => !h.to_time) : undefined;
  const parentId = text(doc.parent_work_order);
  const hold = async (why: string, note: string) => {
    setBusy("hold");
    const refused = await holdJob(v, why, note);
    setBusy(null);
    if (refused) return void toast(refused, "error");
    v.setRefused([]);
    toast(tr("The work order is on hold."));
    setHolding(false);
  };
  const cancel = async (why: string) => {
    if (await act("cancel_work_order", tr("The work order is cancelled."), { reason: why || undefined })) setCancelling(false);
  };
  const invoiceNow = async () => {
    setBusy("create_invoice");
    const out = await v.run("create_invoice");
    setBusy(null);
    if (!out.ok) return toast(out.message ?? tr("That did not work."), "error");
    toast(tr("The invoice is made as a draft."));
  };
  const trackingLink = async () => {
    if (!requestId) return;
    setBusy("track");
    try {
      const made = await api.post<{ url?: string | null; path: string }>(docPath("ServiceRequest", requestId, "actions", "tracking_link"), {});
      const url = made.url ?? new URL(made.path, window.location.origin).toString();
      try {
        await navigator.clipboard.writeText(url);
        toast(tr("The tracking link is copied."));
      } catch {
        setLink(url);
      }
    } catch (e) {
      toast(reason(e), "error");
    } finally {
      setBusy(null);
    }
  };

  return (
    <div className="fs-page fs-cockpit">
      <nav className="crumbs" aria-label={tr("Breadcrumb")}>
        <Link to="/e/ServiceWorkOrder">{tr("Work orders")}</Link>
        <Icon name="chevronRight" size={12} />
      </nav>
      <header className="fs-co-head">
        <div className="fs-co-title">
          <h1 className="page-title">
            {isolate(text(doc.number) ?? "")} · {text(doc.customer_name) ?? tr("Customer")}
          </h1>
          <p className="page-sub">
            {isolate([text(doc.work_type), text(doc.priority) && tr("{priority} priority", { priority: String(doc.priority) }), text(doc.reported_at) && tr("reported {value}", { value: stamp(Date.parse(String(doc.reported_at)), zone) })].filter(Boolean).join(" · "))}
          </p>
        </div>
        <div className="page-actions">
          <Badge tone={tone(status)}>{isolate(status)}</Badge>
          {text(doc.priority) && doc.priority !== "Medium" && doc.priority !== "Low" && <Badge tone={priorityTone(String(doc.priority))}>{isolate(String(doc.priority))}</Badge>}
          {!cancelled && !submitted && ["New", "Scheduled", "Dispatched"].includes(status) && (
            <Link className={`btn btn-md ${status === "New" ? "btn-primary" : "btn-default"}`} to={board}>
              {status === "New" ? tr("Schedule on the board") : tr("Move on the board")}
            </Link>
          )}
          {status === "Scheduled" && canWrite && (
            <Button variant="primary" loading={busy === "dispatch"} onClick={() => void act("dispatch", tr("Dispatched. The technician is told."))}>
              {tr("Dispatch")}
            </Button>
          )}
          {status === "On Site" && (
            <Button variant="primary" loading={busy === "complete"} onClick={() => void complete()}>
              {tr("Complete")}
            </Button>
          )}
          {status === "Completed" && !invoiceId && canInvoice && (
            <Button variant="primary" icon="file" loading={busy === "create_invoice"} onClick={() => void invoiceNow()}>
              {tr("Create the invoice")}
            </Button>
          )}
          {!cancelled && !submitted && canWrite && !onHold && ["New", "Scheduled", "Dispatched"].includes(status) && (
            <Button loading={busy === "hold"} onClick={() => setHolding(true)}>
              {tr("Put on hold")}
            </Button>
          )}
          {!cancelled && !submitted && canWrite && onHold && (
            <Button variant="primary" loading={busy === "resume"} onClick={() => void act("resume", tr("The work order is resumed."))}>
              {tr("Resume")}
            </Button>
          )}
          {["On Site", "Completed", "Invoiced"].includes(status) && (
            <Button icon="plus" onClick={() => setFollowing(true)}>
              {tr("Create a follow-up")}
            </Button>
          )}
          {!cancelled && !submitted && canWrite && (
            <Button variant="danger" onClick={() => setCancelling(true)}>
              {tr("Cancel")}
            </Button>
          )}
          {v.switch && (
            <Link className="icon-btn" to="?as=field" title={tr("Open it as the technician sees it")} aria-label={tr("Open it as the technician sees it")}>
              <Icon name="user" size={15} />
            </Link>
          )}
          <Link className="icon-btn" to={`/e/ServiceWorkOrder/${id}`} title={tr("Open the full form")} aria-label={tr("Open the full form")}>
            <Icon name="expand" size={15} />
          </Link>
        </div>
      </header>

      <ol className="fs-steps" aria-label={tr("Where the work order is")}>
        {stages.map((s) => (
          <li key={s.name} data-state={s.state} aria-current={s.state === "current" ? "step" : undefined}>
            {isolate(s.name)}
          </li>
        ))}
      </ol>
      {cancelled && (
        <Alert tone="error">
          {tr("Cancelled")}{text(doc.cancelled_at) ? ` ${stamp(Date.parse(String(doc.cancelled_at)), zone)}` : ""}
          {text(doc.cancellation_reason) ? `: ${text(doc.cancellation_reason)}` : "."}
        </Alert>
      )}
      {onHold && (
        <Alert tone="warning">
          {isolate(
            tr("On hold since {time}: {reason}", {
              time: openHold?.from_time ? stamp(Date.parse(openHold.from_time), zone) : "",
              reason: [openHold?.reason, text(openHold?.note)].filter(Boolean).join(", "),
            }),
          )}
        </Alert>
      )}
      {parentId && (
        <p className="faint">
          <Link to={`/w/${parentId}`}>{isolate(tr("Follows {number}", { number: titles.parent_work_order ?? parentId }))}</Link>
        </p>
      )}
      <Refusals list={ctx.refused} />

      <div className="fs-co-body">
        <section className="fs-co-main" aria-label={tr("The work order")}>
          <Tabs
            id="wo"
            tabs={[
              { id: "job", label: tr("The job") },
              { id: "discussion", label: tr("Discussion") },
            ]}
            value={tab}
            onChange={(t) => setTab(t as "job" | "discussion")}
          />
          <TabPanel id="wo" tab={tab}>
          {tab === "discussion" ? (
            <CollabPanel entity="ServiceWorkOrder" id={id} canWrite={canWrite} />
          ) : (
            <div className="fs-co-job">
              {(clocks.length > 0 || sla) && (
                <section className="fs-card-box" aria-label={tr("Service level")}>
                  <h2 className="fs-sec-h">
                    {tr("Service level")}{isolate(" ")}
                    {sla && (
                      <Badge tone={sla.tone} title={sla.title}>
                        {isolate(sla.text)}
                      </Badge>
                    )}
                  </h2>
                  <ul className="fs-clocks">
                    {clocks.map((c) => (
                      <li key={c.label} data-state={c.state}>
                        <span className="faint">{isolate(c.label)}</span> <strong>{isolate(stamp(c.due, zone))}</strong>
                        <span className="fs-clock-text">{isolate(c.text)}</span>
                      </li>
                    ))}
                  </ul>
                </section>
              )}

              <section className="fs-card-box" aria-label={tr("Customer, site and equipment")}>
                <h2 className="fs-sec-h">{tr("Customer and site")}</h2>
                <dl className="fs-facts">
                  <dt>{tr("Customer")}</dt>
                  <dd>{text(doc.customer) ? <LinkTitle to="Customer" id={String(doc.customer)} title={titles.customer} /> : "—"}</dd>
                  {(text(doc.contact_name) || text(doc.contact_phone) || text(doc.contact_email)) && (
                    <>
                      <dt>{tr("Contact")}</dt>
                      <dd>
                        {[text(doc.contact_name), text(doc.contact_phone) && <a key="p" href={`tel:${String(doc.contact_phone).replace(/[^\d+]/g, "")}`}>{isolate(String(doc.contact_phone))}</a>, text(doc.contact_email) && <a key="e" href={`mailto:${String(doc.contact_email)}`}>{isolate(String(doc.contact_email))}</a>]
                          .filter(Boolean)
                          .map((x, i) => (
                            <span key={i}>
                              {i ? " · " : ""}
                              {x}
                            </span>
                          ))}
                      </dd>
                    </>
                  )}
                  {text(doc.site_address) && (
                    <>
                      <dt>{tr("Site")}</dt>
                      <dd className="fs-pre">
                        {isolate(text(doc.site_address) ?? "")}
                        {titles.territory ? `\n${titles.territory}` : ""}
                      </dd>
                    </>
                  )}
                  {equipmentId && (
                    <>
                      <dt>{tr("Equipment")}</dt>
                      <dd>
                        <LinkTitle to="CustomerEquipment" id={equipmentId} title={titles.equipment} />
                        {text(doc.serial_no) && <span className="faint"> {tr("· serial")} {isolate(text(doc.serial_no) ?? "")}</span>}
                        {equipment.data && (
                          <p className="faint">
                            {isolate([text(equipment.data.warranty_end) && tr("warranty until {warranty_end}", { warranty_end: formatDate(equipment.data.warranty_end) }), text(equipment.data.last_service_date) && tr("last serviced {last_service_date}", { last_service_date: formatDate(equipment.data.last_service_date) })].filter(Boolean).join(" · "))}
                          </p>
                        )}
                      </dd>
                    </>
                  )}
                  {text(doc.description) && (
                    <>
                      <dt>{tr("Problem")}</dt>
                      <dd className="fs-pre">{isolate(text(doc.description) ?? "")}</dd>
                    </>
                  )}
                  {Array.isArray(doc.required_skills) && doc.required_skills.length > 0 && (
                    <>
                      <dt>{tr("Needs")}</dt>
                      <dd>{isolate((doc.required_skills as { skill?: string; _titles?: Record<string, string> }[]).map((r) => r._titles?.skill ?? r.skill).join(", "))}</dd>
                    </>
                  )}
                </dl>
                <div className="fs-badges">
                  {doc.under_warranty === true && <Badge tone="blue">{tr("Under warranty")}</Badge>}
                  {text(doc.service_contract) && (
                    <Badge tone="purple">
                      <Link to={`/e/ServiceContract/${String(doc.service_contract)}`}>{tr("Contract")} {titles.service_contract ?? ""}</Link>
                    </Badge>
                  )}
                  {doc.parts_covered === true && <Badge tone="green">{tr("Parts are free")}</Badge>}
                  {doc.labour_covered === true && <Badge tone="green">{tr("Labour is free")}</Badge>}
                </div>
              </section>

              <section className="fs-card-box" aria-label={tr("Visits")}>
                <h2 className="fs-sec-h">{tr("Visits")}</h2>
                {visits.isPending ? (
                  <ListSkeleton rows={2} />
                ) : visits.error ? (
                  <p className="muted">{tr("The visits could not be loaded.")}</p>
                ) : visits.data.length ? (
                  <ul className="fs-visits">
                    {visits.data.map((a) => (
                      <li key={a.id} data-status={a.status?.toLowerCase().replace(/\s+/g, "-")}>
                        <Link to={`/e/ServiceAppointment/${a.id}`}>{isolate(a.number ?? "")}</Link>
                        <Badge tone={tone(a.status ?? "")}>{isolate(a.status ?? "")}</Badge>
                        <span>
                          {a.scheduled_start && a.scheduled_end
                            ? `${dayLabel(dayOf(Date.parse(a.scheduled_start), zone))}, ${clock(Date.parse(a.scheduled_start), zone)}–${clock(Date.parse(a.scheduled_end), zone)}`
                            : ""}
                        </span>
                        {a.actual_start && (
                          <span className="faint">
                            {tr("on site")} {isolate(clock(Date.parse(a.actual_start), zone))}
                            {a.actual_end ? `–${clock(Date.parse(a.actual_end), zone)}` : ""}
                          </span>
                        )}
                      </li>
                    ))}
                  </ul>
                ) : (
                  <p className="muted">{tr("Not scheduled yet.")}</p>
                )}
                {Array.isArray(doc.crew) && doc.crew.length > 0 && (
                  <p className="muted">{tr("Crew:")} {isolate((doc.crew as { technician_name?: string }[]).map((c) => c.technician_name).filter(Boolean).join(", "))}</p>
                )}
                <ol className="fs-history" aria-label={tr("What happened")}>
                  {events.map((e) => (
                    <li key={e.text + e.at}>
                      <time className="faint">{isolate(stamp(e.at, zone))}</time> {isolate(e.text)}
                    </li>
                  ))}
                </ol>
              </section>

              <Checklist ctx={ctx} />
              <Photos ctx={ctx} />
              <Parts ctx={ctx} />
              <Tasks ctx={ctx} />
              <Time ctx={ctx} />
              <Expenses ctx={ctx} />
              <Signoff ctx={ctx} />
              <Payment ctx={ctx} />

              <section className="fs-card-box" aria-label={tr("Cost against billable")}>
                <h2 className="fs-sec-h">{tr("Cost and bill")}</h2>
                <div className="fs-money">
                  <dl className="fs-facts">
                    <dt>{tr("Billable time")}</dt>
                    <dd>{isolate(hoursText(doc.billable_hours as string))} {tr("h of")} {isolate(hoursText(doc.labour_hours as string))} h{doc.labour_covered === true ? tr(" (free: covered)") : ""}</dd>
                    <dt>{tr("Expenses")}</dt>
                    <dd>{isolate(formatDecimal(money.expenses, 2))}</dd>
                    {money.cost != null && (
                      <>
                        <dt>{tr("Labour cost")}</dt>
                        <dd>{isolate(formatDecimal(money.labour ?? 0, 2))}</dd>
                        <dt>{tr("Parts cost")}</dt>
                        <dd>{isolate(formatDecimal(money.parts ?? 0, 2))}</dd>
                        <dt>{tr("It cost")}</dt>
                        <dd>
                          <strong>{isolate(formatDecimal(money.cost, 2))}</strong>
                        </dd>
                      </>
                    )}
                    {billedTotal != null && (
                      <>
                        <dt>{tr("Billed")}</dt>
                        <dd>
                          <strong>{isolate(formatDecimal(billedTotal, 2))}</strong>
                        </dd>
                      </>
                    )}
                    {difference != null && (
                      <>
                        <dt>{tr("Difference")}</dt>
                        <dd data-negative={difference.startsWith("-") || undefined}>{isolate(formatDecimal(difference, 2))}</dd>
                      </>
                    )}
                  </dl>
                </div>
                {money.cost == null && <p className="faint">{tr("Costs are only shown to those who may see them.")}</p>}
              </section>

              <section className="fs-card-box" aria-label={tr("Invoice")}>
                <h2 className="fs-sec-h">{tr("Invoice")}</h2>
                {invoiceId ? (
                  invoice.isPending ? (
                    <ListSkeleton rows={2} />
                  ) : (
                    <>
                      <p>
                        <LinkTitle to="SalesInvoice" id={invoiceId} title={titles.sales_invoice} />{isolate(" ")}
                        {text(invoice.data?.status) && <Badge tone={statusTone(invoice.data?.status, INVOICE_TONE)}>{isolate(String(invoice.data?.status))}</Badge>}
                      </p>
                      {lines.length > 0 ? (
                        <div className="table-wrap">
                        <table className="table fs-invoice">
                          <thead>
                            <tr>
                              <th>{tr("What")}</th>
                              <th className="num">{tr("Qty")}</th>
                              <th className="num">{tr("Rate")}</th>
                              <th className="num">{tr("Amount")}</th>
                            </tr>
                          </thead>
                          <tbody>
                            {lines.map((l, i) => (
                              <tr key={i} data-free={l.free || undefined}>
                                <td>
                                  {isolate(l.text)} {l.free && <Badge tone="green">{tr("Covered")}</Badge>}
                                </td>
                                <td className="num">{isolate(formatDecimal(l.qty))}</td>
                                <td className="num">{isolate(formatDecimal(l.rate, 2))}</td>
                                <td className="num">{isolate(formatDecimal(l.amount, 2))}</td>
                              </tr>
                            ))}
                          </tbody>
                          {text(invoice.data?.grand_total) && (
                            <tfoot>
                              <tr>
                                <td colSpan={3}>{tr("Total")}</td>
                                <td className="num">{isolate(formatDecimal(invoice.data?.grand_total, 2))}</td>
                              </tr>
                            </tfoot>
                          )}
                        </table>
                        </div>
                      ) : invoice.error ? (
                        <p className="muted">{tr("The invoice's lines are not yours to see.")}</p>
                      ) : null}
                    </>
                  )
                ) : status === "Completed" ? (
                  <p className="muted">{tr("Not invoiced yet. The invoice is made once, with warranty and contract cover as a full discount.")}</p>
                ) : (
                  <p className="muted">{tr("It is invoiced once the work is completed.")}</p>
                )}
              </section>
            </div>
          )}
          </TabPanel>
        </section>

        <aside className="fs-co-side" aria-label={tr("Details")}>
          <RecordFields meta={meta} doc={doc} save={(n, val) => ctx.save({ [n]: val }).then(() => undefined)} only={["Job", "Contact", "Planning"]} />
          {requestId && (
            <div className="fs-side-box">
              <h3>{tr("Customer tracking")}</h3>
              <Button size="sm" icon="copy" loading={busy === "track"} onClick={() => void trackingLink()}>
                {tr("Copy the tracking link")}
              </Button>
              {link && <input className="input" readOnly aria-label={tr("Tracking link")} value={link} onFocus={(e) => e.currentTarget.select()} />}
            </div>
          )}
          {equipmentId && (
            <div className="fs-side-box">
              <h3>{tr("Earlier jobs on this equipment")}</h3>
              {earlier.isPending ? (
                <ListSkeleton rows={2} />
              ) : earlier.data?.length ? (
                <ul className="fs-earlier">
                  {earlier.data.map((e) => (
                    <li key={String(e.id)}>
                      <Link to={`/w/${String(e.id)}`}>{isolate(String(e.number))}</Link> <Badge tone={tone(String(e.status))}>{isolate(String(e.status))}</Badge>
                      <p className="faint">
                        {isolate([text(e.work_type), text(e.completed_at) ?? text(e.reported_at) ? stamp(Date.parse(String(e.completed_at ?? e.reported_at)), zone) : null].filter(Boolean).join(" · "))}
                      </p>
                      {text(e.description) && <p className="fs-clamp-2">{isolate(text(e.description) ?? "")}</p>}
                    </li>
                  ))}
                </ul>
              ) : (
                <p className="muted">{tr("None. This is its first job.")}</p>
              )}
            </div>
          )}
        </aside>
      </div>
      {cancelling && <CancelDialog onClose={() => setCancelling(false)} onCancel={cancel} />}
      {holding && <HoldDialog onClose={() => setHolding(false)} onHold={hold} />}
      {following && <FollowUpDialog id={id} office onClose={() => setFollowing(false)} />}
    </div>
  );
}
