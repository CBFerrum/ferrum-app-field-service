// Planning the day with Maps: the dispatcher asks for a plan of the waiting work orders over the technicians working that day, sees
// the proposal (who goes where, and what could not be placed) once Maps has solved it, and applies it. Applying schedules each
// visit on its own: those changed since the plan, or that no longer fit, are listed, never forced.

import { useMutation, useQuery } from "@tanstack/react-query";
import { useState } from "react";
import { isolate, t as tr } from "@ferrum/client";
import { Alert, Badge, Button } from "@ferrum/kit";
import { type Applied, applyPlan, type PlanResult, planDay, planResult, reason, settingsId } from "./api";
import { clock } from "./time";

/** What the panel shows for one plan, as its parts (so a screen test can give it each state). */
export function PlanView({
  result,
  applied,
  zone,
  canApply,
  busy,
  onApply,
}: {
  result: PlanResult | null;
  applied: Applied | null;
  zone: string;
  canApply: boolean;
  busy: boolean;
  onApply: () => void;
}) {
  if (!result) return null;
  const name = (n: string, c: string) => isolate(`${n} · ${c}`);
  if (applied) {
    return (
      <div className="fs-plan" aria-live="polite">
        <p>
          <strong>{applied.scheduled.length === 1 ? tr("1 visit scheduled") : tr("{n} visits scheduled", { n: applied.scheduled.length })}</strong>
        </p>
        {applied.conflicts.length > 0 && (
          <Alert tone="warning">
            <strong>{tr("Not scheduled: in the way")}</strong>
            <ul>
              {applied.conflicts.map((c) => (
                <li key={c.work_order}>{isolate(c.reason)}</li>
              ))}
            </ul>
          </Alert>
        )}
        {applied.changed.length > 0 && (
          <Alert tone="info">{applied.changed.length === 1 ? tr("1 work order changed since the plan and was left as it is.") : tr("{n} work orders changed since the plan and were left as they are.", { n: applied.changed.length })}</Alert>
        )}
      </div>
    );
  }
  if (result.status === "Queued" || result.status === "Solving") {
    return (
      <p className="fs-plan" role="status">
        {tr("Planning the day…")}
      </p>
    );
  }
  if (result.status === "Failed") return <Alert tone="error">{isolate(tr("Could not plan: {reason}", { reason: result.error ?? tr("the solver stopped") }))}</Alert>;
  const placed = result.routes.reduce((n, r) => n + r.stops.length, 0);
  return (
    <div className="fs-plan">
      <p>
        <strong>{placed === 1 ? tr("1 job placed") : tr("{n} jobs placed", { n: placed })}</strong>
        {result.matrix && result.matrix !== "road" && result.matrix !== "Road" && <Badge tone="amber">{tr("estimated travel")}</Badge>}
      </p>
      {result.routes
        .filter((r) => r.stops.length)
        .map((r) => (
          <section key={r.technician} aria-label={r.technician_name ?? tr("Technician")}>
            <h3>{isolate(r.technician_name ?? tr("Technician"))}</h3>
            <ol>
              {r.stops.map((s) => (
                <li key={s.work_order}>
                  {s.start && <span className="faint">{isolate(clock(Date.parse(s.start), zone))} </span>}
                  {name(s.number, s.customer_name)}
                </li>
              ))}
            </ol>
          </section>
        ))}
      {result.unassigned.length > 0 && (
        <Alert tone="warning">
          <strong>{tr("Could not be placed")}</strong>
          <ul>
            {result.unassigned.map((u) => (
              <li key={u.work_order}>
                {name(u.number, u.customer_name)}: {isolate(u.reasons.join(", ") || tr("no technician could take it"))}
              </li>
            ))}
          </ul>
        </Alert>
      )}
      {canApply && placed > 0 && (
        <Button variant="primary" loading={busy} onClick={onApply}>
          {tr("Apply the plan")}
        </Button>
      )}
    </div>
  );
}

/** The panel on the board: "Plan the day" asks, the result is looked at until it is solved, "Apply" schedules. */
export function PlanDay({ day, territory, zone, canApply }: { day: string; territory: string; zone: string; canApply: boolean }) {
  const [plan, setPlan] = useState<string | null>(null);
  const [applied, setApplied] = useState<Applied | null>(null);
  const [error, setError] = useState<string | null>(null);
  const settings = useQuery({ queryKey: ["fs", "settings"], queryFn: settingsId, staleTime: 10 * 60_000 });
  const asked = useMutation({
    mutationFn: () => planDay(settings.data!, day, territory || null),
    onSuccess: (r) => {
      setPlan(r.plan);
      setApplied(null);
      setError(null);
    },
    onError: (e) => setError(reason(e)),
  });
  const result = useQuery({
    queryKey: ["fs", "plan", plan],
    enabled: !!plan && !!settings.data,
    queryFn: () => planResult(settings.data!, plan!),
    refetchInterval: (q) => (q.state.data && (q.state.data.status === "Done" || q.state.data.status === "Failed") ? false : 2000),
  });
  const apply = useMutation({
    mutationFn: () => applyPlan(settings.data!, plan!),
    onSuccess: setApplied,
    onError: (e) => setError(reason(e)),
  });
  return (
    <section className="fs-planpanel" aria-label={tr("Plan the day")}>
      <Button loading={asked.isPending} disabled={!settings.data} onClick={() => asked.mutate()}>
        {tr("Plan the day")}
      </Button>
      {error && <Alert tone="error">{isolate(error)}</Alert>}
      <PlanView result={result.data ?? (plan ? { plan, status: "Queued", routes: [], unassigned: [] } : null)} applied={applied} zone={zone} canApply={canApply} busy={apply.isPending} onApply={() => apply.mutate()} />
    </section>
  );
}
