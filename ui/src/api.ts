// Field Service's requests: the dispatch board, and the actions on work orders and appointments.
// The server holds the rules (who is free, what may move, what may be completed); these only ask
// and pass its answers on.

import { api, ApiError, docPath, errorMessage } from "@ferrum/client";
import type { Board } from "./board";
import { sentence } from "./reason";

export const BOARD = "/api/app/field_service/dispatch";

/** The message of a failed request, from its field refusals when there are any (a clash names the
 *  appointment in the way). */
export function reason(e: unknown): string {
  return (e instanceof ApiError && sentence(e.fields)) || errorMessage(e, false);
}

export const loadBoard = (q: { from: string; to: string; territory?: string | null }, signal?: AbortSignal) =>
  api.get<Board>(BOARD, { from: q.from, to: q.to, territory: q.territory ?? undefined }, signal);

/** One technician as the server ranks them for a slot. */
export interface Suggestion {
  technician: string;
  technician_name: string;
  eligible: boolean;
  score: number;
  distance_km: string | null;
  travel_minutes: number | null;
  travel_from: string | null;
  territory: string | null;
  territory_name: string | null;
  within_working_hours: boolean;
  jobs_that_day: number;
  reasons: string[];
}

export interface Suggestions {
  work_order: string;
  start: string;
  end: string;
  technicians: Suggestion[];
}

const iso = (t: number) => new Date(t).toISOString();

export const act = <T = unknown>(entity: string, id: string, action: string, body: unknown = {}) => api.post<T>(docPath(entity, id, "actions", action), body);

export const suggest = (workOrder: string, start: number, end: number, signal?: AbortSignal) =>
  api.post<Suggestions>(docPath("ServiceWorkOrder", workOrder, "actions", "suggest_technicians"), { start: iso(start), end: iso(end) }, { signal });

/** What planning a job sends: the technicians, the slot and, when chosen, the resources the visit holds. */
export const scheduleBody = (technicians: string[], start: number, end: number, resources?: string[]) => ({
  technicians,
  start: iso(start),
  end: iso(end),
  ...(resources?.length ? { resources } : {}),
});

/** Plans a waiting job: a new appointment for these technicians (and resources). */
export const scheduleJob = (workOrder: string, technicians: string[], start: number, end: number, resources?: string[]) =>
  act("ServiceWorkOrder", workOrder, "schedule", scheduleBody(technicians, start, end, resources));

export const dispatchJob = (workOrder: string) => act("ServiceWorkOrder", workOrder, "dispatch");

export const cancelVisit = (appointment: string) => act("ServiceAppointment", appointment, "cancel_appointment");

interface CrewRow {
  id?: string;
  technician: string;
}

interface AppointmentDoc {
  version: number;
  technicians?: { id: string; technician: string }[];
}

/** Moves an appointment in time and, when asked, from one technician to another or adds one: the
 *  appointment as it stands is read first, so the change goes against its version and the crew's
 *  other members (who may be in lanes the board is not showing) stay. */
export async function moveVisit(appointment: string, to: { start: number; end: number; swap?: { from: string; to: string; add?: boolean } }) {
  const doc = await api.get<AppointmentDoc>(docPath("ServiceAppointment", appointment));
  let crew: CrewRow[] = (doc.technicians ?? []).map((r) => ({ id: r.id, technician: r.technician }));
  const s = to.swap;
  if (s && s.from !== s.to) {
    if (crew.some((r) => r.technician === s.to)) crew = s.add ? crew : crew.filter((r) => r.technician !== s.from);
    else crew = s.add ? [...crew, { technician: s.to }] : crew.map((r) => (r.technician === s.from ? { technician: s.to } : r));
  }
  return api.patch(docPath("ServiceAppointment", appointment), { scheduled_start: iso(to.start), scheduled_end: iso(to.end), technicians: crew }, { ifMatch: doc.version });
}

// ───────────── with Maps (the connector package) ─────────────

/** Maps' consent text for sharing a phone's position, and its version; 404 where Maps is not installed. */
export const consentText = (signal?: AbortSignal) => api.get<{ text: string; version: number }>("/api/app/maps/consent", undefined, signal);

/** The technician's own switch: on after reading the text (its version goes with it), or off. */
export const shareLocation = (technician: string, on: boolean, version?: number) =>
  act<{ sharing: string; sharing_until: string | null }>("Technician", technician, "share_location", { on, ...(version != null ? { consent_version: version } : {}) });

export const settingsId = () => api.get<{ rows: { id: string }[] }>("/api/v1/FieldServiceSettings", { fields: "id", limit: 1 }).then((r) => r.rows[0]?.id ?? null);

/** Asks Maps to plan the day's waiting work orders over the technicians who work it. */
export const planDay = (settings: string, date: string, territory?: string | null) =>
  act<{ plan: string; skipped: { work_order?: string; technician?: string; reason: string }[]; jobs: number; technicians: number }>("FieldServiceSettings", settings, "plan_day", {
    date,
    ...(territory ? { territory } : {}),
  });

export interface PlanStop {
  work_order: string;
  number: string;
  customer_name: string;
  start: string | null;
  leave: string | null;
}

export interface PlanResult {
  plan: string;
  status: "Queued" | "Solving" | "Done" | "Failed";
  error?: string | null;
  matrix?: string | null;
  routes: { technician: string; technician_name: string | null; stops: PlanStop[] }[];
  unassigned: { work_order: string; number: string; customer_name: string; reasons: string[] }[];
}

export const planResult = (settings: string, plan: string) => act<PlanResult>("FieldServiceSettings", settings, "plan_result", { plan });

export interface Applied {
  scheduled: { work_order: string; appointment: string | null; technician: string; start: string }[];
  conflicts: { work_order: string; technician: string; reason: string }[];
  changed: { work_order: string }[];
  unassigned: unknown[];
}

/** Applies a plan once: the same key answers the same receipt however often it is sent. */
export const applyPlan = (settings: string, plan: string) =>
  api.post<Applied>(docPath("FieldServiceSettings", settings, "actions", "apply_plan"), { plan }, { idempotencyKey: `apply:${plan}`, idempotencyDigest: plan });

/** Opens the job's inspection form (Forms): its one link, made on the first press and the same after. */
export const openInspection = (workOrder: string) =>
  api.post<{ link: string; opened: boolean }>(docPath("ServiceWorkOrder", workOrder, "actions", "open_inspection"), {}, { idempotencyKey: `inspection:${crypto.randomUUID()}` });

/** The customer's sign-off through Sign (with Sign): a request for the work report, signed in person on this device. */
export const signOff = (workOrder: string, signer: string, email?: string) =>
  api.post<{ sign_request: string; sign_off: string }>(
    docPath("ServiceWorkOrder", workOrder, "actions", "sign_off"),
    { signer_name: signer, signer_email: email || undefined },
    { idempotencyKey: `signoff:${crypto.randomUUID()}` },
  );

/** The signing page, once Sign has sent the request (`ready` false until then). The host says they checked who signs. */
export const signOffLink = (workOrder: string) =>
  api.post<{ ready: boolean; url: string | null; expires_at: string | null }>(docPath("ServiceWorkOrder", workOrder, "actions", "sign_off_link"), { checked_identity: true }, {
    idempotencyKey: `signoff-link:${crypto.randomUUID()}`,
  });

export const withdrawSignOff = (workOrder: string) =>
  api.post<{ sign_off: string }>(docPath("ServiceWorkOrder", workOrder, "actions", "withdraw_sign_off"), {}, { idempotencyKey: `signoff-void:${crypto.randomUUID()}` });

/** Payment on site (with Payments): one payment of what the invoice owes, its pay link answered; an open one again. */
export const takePayment = (workOrder: string, send: boolean) =>
  api.post<{ payment: string; pay_url: string | null; amount: string; expires_at: string | null; sent: boolean }>(
    docPath("ServiceWorkOrder", workOrder, "actions", "take_payment"),
    { send },
    { idempotencyKey: `take-payment:${crypto.randomUUID()}` },
  );

/** Cash taken on site, recorded on the cash account (Payments asks its grant). */
export const recordCash = (workOrder: string, amount: string, reference: string) =>
  api.post<{ payment: string; status: string; captured_amount: string }>(
    docPath("ServiceWorkOrder", workOrder, "actions", "record_cash"),
    { amount, reference },
    { idempotencyKey: `cash:${crypto.randomUUID()}` },
  );
