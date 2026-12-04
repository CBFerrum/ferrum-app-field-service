// The job as the technician works it, on a phone: where it is and who to call, then the checklist,
// parts, time, expenses, photos and sign-off to fill in as they go, and a bar that is always in
// reach and offers only the next step: start travel, arrive, complete. Without a connection all of
// it works on the job as this phone kept it, and what is done waits to be sent (offline.ts).

import { useEffect, useRef, useState } from "react";
import { Link, useNavigate } from "react-router";
import { type FieldError, t, isolate } from "@ferrum/client";
import { Alert, Badge, Button, confirmDialog, Dialog, Field, Icon, SaveStatus, toast } from "@ferrum/kit";
import { directionsUrl, nextStep, rescheduled, telUrl, waiting } from "./journey";
import { openInspection, reason, recordCash, takePayment } from "./api";
import { gaps, type Gap, inspection, readings, type Rules } from "./job";
import { scrollBehavior } from "./motion";
import { Photos, Signoff } from "./Proof";
import { sentence } from "./reason";
import { slaChip } from "./sla";
import { priorityTone, tone } from "./status";
import { type Ctx, Checklist, Expenses, Parts, Tasks, Time } from "./Sections";
import { clock, dayLabel, dayOf, span } from "./time";
import type { Outcome } from "./useWork";

/** What the page needs from the work order's data. */
export interface View {
  ctx: Ctx;
  rules: Rules;
  /** Runs an action of the work order. */
  run: (action: string, body?: unknown) => Promise<Outcome>;
  setRefused: (f: FieldError[]) => void;
  now: number;
  /** The other way to see the same job, for someone who works and plans both. */
  switch: boolean;
  /** Changes made are still on their way to the server. */
  saving: boolean;
  /** Steps of this job waiting on this phone for the connection. */
  held?: number;
  /** When the job shown was kept, when the server could not be reached. */
  offline?: string | null;
}

const text = (v: unknown) => (typeof v === "string" && v.trim() ? v.trim() : null);

/** What the server refused on completing, as a list. */
export function Refusals({ list }: { list: FieldError[] }) {
  if (!list.length) return null;
  return (
    <Alert tone="error">
      <strong>{t("The job cannot be completed yet.")}</strong>
      <ul>
        {list.map((f, i) => (
          <li key={i}>{isolate(sentence([f]) ?? "")}</li>
        ))}
      </ul>
    </Alert>
  );
}

function jump(section: Gap["section"]) {
  document.getElementById(section)?.scrollIntoView({ behavior: scrollBehavior(), block: "start" });
}

/** The job's inspection form (with Forms): opened by its one link, then its readings once answered. Never queued without a
 *  connection: the form is Forms' page. */
export function Inspection({ ctx }: { ctx: Ctx }) {
  const { doc } = ctx;
  const state = inspection(doc as Parameters<typeof inspection>[0]);
  const [busy, setBusy] = useState(false);
  const [refused, setRefused] = useState<string | null>(null);
  if (state === "none") return null;
  const offline = typeof navigator !== "undefined" && navigator.onLine === false;
  const open = async () => {
    setBusy(true);
    setRefused(null);
    try {
      const out = await openInspection(ctx.id);
      window.open(out.link, "_blank", "noopener");
    } catch (e) {
      setRefused(reason(e));
    } finally {
      setBusy(false);
    }
  };
  const at = text(doc.fsf_inspected_at);
  const lines = readings(doc.fsf_readings);
  return (
    <section className="fs-sec" id="inspection" aria-label={t("Inspection")}>
      <h2 className="fs-sec-h">{t("Inspection")}</h2>
      {refused && <Alert tone="error">{isolate(refused)}</Alert>}
      {state === "answered" ? (
        <>
          <p className="muted">{t("Inspection answered {time}", { time: at ? `${dayLabel(dayOf(Date.parse(at), ctx.zone))}, ${clock(Date.parse(at), ctx.zone)}` : "" })}</p>
          {lines.length > 0 && (
            <dl className="fs-readings">
              {lines.map(([k, v]) => (
                <div key={k}>
                  <dt>{isolate(k)}</dt>
                  <dd>{isolate(v)}</dd>
                </div>
              ))}
            </dl>
          )}
        </>
      ) : (
        <>
          {state === "open" && <p className="muted">{t("Not answered yet")}</p>}
          <Button variant={state === "closed" ? "primary" : "default"} loading={busy} disabled={offline} title={offline ? t("Needs a connection") : undefined} onClick={() => void open()}>
            {state === "closed" ? t("Open inspection form") : t("Continue the inspection")}
          </Button>
          {offline && <p className="faint">{t("Needs a connection")}</p>}
        </>
      )}
    </section>
  );
}

const PAYMENT_TONE: Record<string, "amber" | "green" | "red" | "neutral"> = { "Awaiting Payment": "amber", Paid: "green", Failed: "red", Expired: "neutral" };

/** A payment state in the person's language (each word literal, so the catalogs know it). */
function paymentWord(status: string): string {
  switch (status) {
    case "Awaiting Payment":
      return t("Awaiting Payment");
    case "Paid":
      return t("Paid");
    case "Failed":
      return t("Failed");
    case "Expired":
      return t("Expired");
    default:
      return isolate(status);
  }
}

/** Payment on site (with Payments): a pay link the customer opens, or cash recorded. Money is never queued without a
 *  connection. Shown where the connector's fields are on the job. */
export function Payment({ ctx }: { ctx: Ctx }) {
  const { doc } = ctx;
  const [open, setOpen] = useState<null | "link" | "cash">(null);
  const [send, setSend] = useState(true);
  const [amount, setAmount] = useState("");
  const [receipt, setReceipt] = useState("");
  const [link, setLink] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [refused, setRefused] = useState<string | null>(null);
  if (!("fsp_payment_status" in doc)) return null;
  const status = text(doc.fsp_payment_status);
  const paid = status === "Paid";
  const due = !paid && !!doc.sales_invoice && (doc.status === "Completed" || doc.status === "Invoiced");
  if (!status && !due) return null;
  const offline = typeof navigator !== "undefined" && navigator.onLine === false;
  const run = async (what: () => Promise<void>) => {
    setBusy(true);
    setRefused(null);
    try {
      await what();
      setOpen(null);
    } catch (e) {
      setRefused(reason(e));
    } finally {
      setBusy(false);
    }
  };
  const take = () =>
    run(async () => {
      const out = await takePayment(ctx.id, send);
      setLink(out.pay_url);
    });
  const cash = async () => {
    const ok = await confirmDialog({ title: t("Record cash"), message: t("Record this cash as received for the work order?"), confirmLabel: t("Record cash") });
    if (ok) await run(async () => void (await recordCash(ctx.id, amount.trim(), receipt.trim())));
  };
  return (
    <section className="fs-sec fs-card-box" id="payment" aria-label={t("Payment")}>
      <h2 className="fs-sec-h">
        {t("Payment")} {status && <Badge tone={PAYMENT_TONE[status] ?? "neutral"}>{paymentWord(status)}</Badge>}
      </h2>
      {refused && <Alert tone="error">{isolate(refused)}</Alert>}
      {link && !paid && (
        <Field label={t("Pay link")} htmlFor="pay-link">
          <div className="fs-stop-links">
            <input id="pay-link" className="input" readOnly value={link} />
            <Button size="sm" onClick={() => void navigator.clipboard?.writeText(link)}>
              <Icon name="copy" size={14} />
            </Button>
            <a className="btn btn-default btn-sm" href={link} target="_blank" rel="noopener noreferrer">
              {t("Open")}
            </a>
          </div>
        </Field>
      )}
      {due && (
        <div className="fs-form-actions">
          <Button variant="primary" disabled={offline || busy} title={offline ? t("Needs a connection") : undefined} onClick={() => setOpen("link")}>
            {t("Take payment")}
          </Button>
          <Button disabled={offline || busy} title={offline ? t("Needs a connection") : undefined} onClick={() => setOpen("cash")}>
            {t("Record cash")}
          </Button>
        </div>
      )}
      {offline && due && <p className="faint">{t("Needs a connection")}</p>}
      <Dialog
        open={open === "link"}
        onClose={() => setOpen(null)}
        title={t("Take payment")}
        footer={
          <Button variant="primary" loading={busy} onClick={() => void take()}>
            {t("Take payment")}
          </Button>
        }
      >
        <label className="fs-check">
          <input type="checkbox" checked={send} onChange={(e) => setSend(e.target.checked)} /> {t("Send the link to the customer")}
        </label>
      </Dialog>
      <Dialog
        open={open === "cash"}
        onClose={() => setOpen(null)}
        title={t("Record cash")}
        footer={
          <Button variant="primary" loading={busy} disabled={!amount.trim() || !receipt.trim()} onClick={() => void cash()}>
            {t("Record cash")}
          </Button>
        }
      >
        <Field label={t("Amount received")} htmlFor="cash-amount" required>
          <input id="cash-amount" className="input" inputMode="decimal" value={amount} onChange={(e) => setAmount(e.target.value)} />
        </Field>
        <Field label={t("Receipt number")} htmlFor="cash-receipt" required>
          <input id="cash-receipt" className="input" autoComplete="off" value={receipt} onChange={(e) => setReceipt(e.target.value)} />
        </Field>
      </Dialog>
    </section>
  );
}

export function JobSheet({ v }: { v: View }) {
  const { ctx } = v;
  const { doc } = ctx;
  const navigate = useNavigate();
  const [busy, setBusy] = useState<string | null>(null);
  const [moved, setMoved] = useState<string | null>(null);
  const was = useRef(doc);
  // The dispatcher can move the job while it is open: say so, rather than quietly change the time.
  useEffect(() => {
    const said = rescheduled(was.current, doc, ctx.zone);
    if (said) setMoved(said);
    was.current = doc;
  }, [doc, ctx.zone]);
  const status = String(doc.status ?? "");
  const step = nextStep(status);
  const left = gaps(doc as Parameters<typeof gaps>[0], v.rules);
  const sla = slaChip({ ...doc } as Parameters<typeof slaChip>[0], v.now, ctx.zone);
  const maps = directionsUrl(doc as Parameters<typeof directionsUrl>[0]);
  const tel = telUrl(text(doc.contact_phone));
  const customer = text(doc.customer_name) ?? t("Customer");
  const start = text(doc.scheduled_start);
  const end = text(doc.scheduled_end);
  const equipment = ((doc._titles ?? {}) as Record<string, string>).equipment;
  const note = waiting(status);

  const go = async (action: "start_travel" | "arrive" | "complete") => {
    if (action === "complete") {
      const ok = await confirmDialog({
        title: t("Complete this job?"),
        message: t("The parts leave your van's stock and the job is locked. The customer's invoice follows from what you recorded."),
        confirmLabel: t("Complete the job"),
      });
      if (!ok) return;
    }
    setBusy(action);
    const out = await v.run(action);
    setBusy(null);
    if (out.ok && out.held) {
      v.setRefused([]);
      if (action === "complete") {
        toast(t("No connection: the job is completed when the connection is back."));
        navigate("/day");
      } else toast(t("No connection: it is sent when the connection is back."));
      return;
    }
    if (!out.ok) {
      v.setRefused(out.fields);
      toast(out.fields.length ? t("The job cannot be completed yet. See what is missing.") : (out.message ?? t("That did not work.")), "error");
      if (out.fields.length) window.scrollTo({ top: 0, behavior: scrollBehavior() });
      return;
    }
    v.setRefused([]);
    if (action === "complete") {
      toast(t("Job completed."));
      navigate("/day");
    } else toast(action === "start_travel" ? t("On your way.") : t("You are on site."));
  };

  return (
    <div className="fs-page fs-sheet">
      <nav className="crumbs" aria-label={t("Breadcrumb")}>
        <Link to="/day">{t("My day")}</Link>
        <Icon name="chevronRight" size={12} />
        {v.switch && (
          <Link className="fs-switch-view" to="?as=office">
            {t("Office view")}
          </Link>
        )}
      </nav>
      <header className="fs-sheet-head">
        <div className="fs-sheet-title">
          <h1 className="page-title">{isolate(customer)}</h1>
          <p className="page-sub">{isolate([text(doc.number), text(doc.work_type)].filter(Boolean).join(" · "))}</p>
        </div>
        <div className="fs-sheet-badges">
          {v.saving && (
            <SaveStatus state="saving" />
          )}
          <Badge tone={tone(status)}>{isolate(status)}</Badge>
          {(doc.priority === "Urgent" || doc.priority === "High") && <Badge tone={priorityTone(String(doc.priority))}>{isolate(String(doc.priority))}</Badge>}
          {sla && (
            <Badge tone={sla.tone} title={sla.title}>
              {isolate(sla.text)}
            </Badge>
          )}
        </div>
      </header>
      {(v.offline || (v.held ?? 0) > 0) && (
        <Alert tone="warning">
          <span role="status">
            {v.offline ? t("No connection: this job as this phone kept it at {value}. ", { value: clock(Date.parse(v.offline), ctx.zone) }) : ""}
            {v.held
              ? (v.held === 1 ? t("{value} on this phone, and goes when the connection is back.", { value: v.held === 1 ? t("One step waits") : `${v.held} steps wait` }) : t("{value} on this phone, and go when the connection is back.", { value: v.held === 1 ? t("One step waits") : `${v.held} steps wait` }))
              : t("What you do is kept on this phone and sent when the connection is back.")}
          </span>
        </Alert>
      )}
      {moved && (
        <Alert tone="warning" action={<Button size="sm" onClick={() => setMoved(null)}>{t("Got it")}</Button>}>
          {isolate(moved)}
        </Alert>
      )}
      <Refusals list={ctx.refused.filter((f) => !f.row || f.row[0] === "checklist")} />
      {status === "Cancelled" && <Alert tone="error">{t("This job was cancelled")}{text(doc.cancellation_reason) ? `: ${text(doc.cancellation_reason)}` : "."}</Alert>}

      <section className="fs-sec fs-where" aria-label={t("Where and who")}>
        {text(doc.site_address) && <p className="fs-address">{isolate(text(doc.site_address) ?? "")}</p>}
        {start && end && (
          <p className="muted">
            {isolate(dayLabel(dayOf(Date.parse(start), ctx.zone)))}, {isolate(clock(Date.parse(start), ctx.zone))}–{isolate(clock(Date.parse(end), ctx.zone))} ({isolate(span(Math.max(0, Date.parse(end) - Date.parse(start))))})
          </p>
        )}
        {(maps || tel) && (
          <div className="fs-stop-links">
            {maps && (
              <a className="btn btn-default" href={maps} target="_blank" rel="noopener noreferrer">
                <Icon name="external" size={15} /> {t("Directions")}
              </a>
            )}
            {tel && (
              <a className="btn btn-default" href={tel}>
                <Icon name="user" size={15} /> {t("Call")}{text(doc.contact_name) ? ` ${text(doc.contact_name)!.split(" ")[0]}` : ""}
              </a>
            )}
          </div>
        )}
        {(equipment || text(doc.serial_no)) && (
          <p>
            <span className="faint">{t("Equipment")} </span>
            {isolate([equipment, text(doc.serial_no) && t("serial {serial_no}", { serial_no: text(doc.serial_no) ?? "" })].filter(Boolean).join(", "))}
            {doc.under_warranty === true && (
              <>
                {isolate(" ")}
                <Badge tone="blue">{t("Under warranty")}</Badge>
              </>
            )}
          </p>
        )}
        {text(doc.description) && (
          <div>
            <h2 className="fs-sec-h">{t("The problem")}</h2>
            <p className="fs-pre">{isolate(text(doc.description) ?? "")}</p>
          </div>
        )}
      </section>

      <Checklist ctx={ctx} />
      <Parts ctx={ctx} />
      <Tasks ctx={ctx} />
      <Time ctx={ctx} />
      <Expenses ctx={ctx} />
      <Photos ctx={ctx} />
      <Inspection ctx={ctx} />
      <Signoff ctx={ctx} />
      <Payment ctx={ctx} />

      {/* The one step the job offers next, always in reach. */}
      <div className="fs-bar" role="region" aria-label={t("Next step")}>
        {step ? (
          <>
            <div className="fs-bar-text">
              {step.action === "complete" && left.length > 0 ? (
                <>
                  <strong>{t("Still to do")}</strong>
                  <span className="fs-bar-gaps">
                    {left.map((g) => (
                      <button key={g.text} type="button" className="link-btn" onClick={() => jump(g.section)}>
                        {isolate(g.text)}
                      </button>
                    ))}
                  </span>
                </>
              ) : (
                <strong>{step.action === "complete" ? t("Everything is in") : status === "Dispatched" ? t("Ready to go") : t("On your way")}</strong>
              )}
            </div>
            {status === "Dispatched" && (
              <Button size="md" disabled={!!busy} loading={busy === "arrive"} onClick={() => void go("arrive")} title={t("Skip the travel step: you are already there")}>
                {t("Already here")}
              </Button>
            )}
            <Button variant="primary" size="md" disabled={!!busy && busy !== step.action} loading={busy === step.action} onClick={() => void go(step.action)}>
              {isolate(step.label)}
            </Button>
          </>
        ) : (
          <>
            <div className="fs-bar-text">
              <strong>{note ?? status}</strong>
            </div>
            <Link className="btn btn-default btn-md" to="/day">
              {t("Back to my day")}
            </Link>
          </>
        )}
      </div>
    </div>
  );
}
