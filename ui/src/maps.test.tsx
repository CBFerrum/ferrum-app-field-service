// The Maps connector's screens, drawn on the server with the data they would be given.

import { renderToStaticMarkup } from "react-dom/server";
import { MemoryRouter } from "react-router";
import { describe, expect, it } from "vitest";
import type { Applied, PlanResult } from "./api";
import type { Board } from "./board";
import { canMap, MapToggle, markers } from "./MapPane";
import { PlanView } from "./PlanPanel";
import { ConsentDialog, SharingState } from "./Sharing";

const html = (node: React.ReactNode) => renderToStaticMarkup(<MemoryRouter>{node}</MemoryRouter>);

const board: Board = {
  from: "2026-11-02",
  to: "2026-11-02",
  time_zone: "UTC",
  travel_speed_kmh: "40",
  technicians: [{ technician: "t1", technician_name: "Alice Smith" } as never],
  unscheduled: [
    { work_order: "w1", number: "FSWO-1", customer_name: "Acme", priority: "High", site: { latitude: "51.5", longitude: "-0.1" } } as never,
    { work_order: "w2", number: "FSWO-2", customer_name: "Beta", priority: null, site: null } as never,
  ],
};

describe("the board's map", () => {
  it("map_toggle_hidden_without_positions_key", () => {
    expect(canMap(board)).toBe(false);
    expect(html(<MapToggle board={board} on={false} onToggle={() => {}} />)).toBe("");
    expect(html(<MapToggle board={undefined} on={false} onToggle={() => {}} />)).toBe("");
    expect(html(<MapToggle board={{ ...board, positions: [] }} on onToggle={() => {}} />)).toContain("Map");
  });

  it("draws the waiting jobs that have a place and the technicians who share, by name", () => {
    const shown = markers({ ...board, positions: [{ technician: "t1", lat: 51.51, lng: -0.13, at: "2026-11-02T10:05:00Z" }] });
    expect(shown.map((m) => [m.id, m.kind, m.label])).toEqual([
      ["job:w1", "job", "FSWO-1 · Acme"],
      ["person:t1", "person", "Alice Smith"],
    ]);
    expect(shown[1].status).toContain("10:05");
  });
});

const solved: PlanResult = {
  plan: "p1",
  status: "Done",
  matrix: "estimate",
  routes: [{ technician: "t1", technician_name: "Alice Smith", stops: [{ work_order: "w1", number: "FSWO-1", customer_name: "Acme", start: "2026-11-02T09:00:00Z", leave: "2026-11-02T09:45:00Z" }] }],
  unassigned: [{ work_order: "w2", number: "FSWO-2", customer_name: "Beta", reasons: ["SKILL_CONSTRAINT"] }],
};

describe("the plan of the day", () => {
  it("plan_panel_shows_progress_proposal_and_applied_summary", () => {
    const view = (result: PlanResult | null, applied: Applied | null = null, canApply = true) => html(<PlanView result={result} applied={applied} zone="UTC" canApply={canApply} busy={false} onApply={() => {}} />);
    expect(view(null)).toBe("");
    expect(view({ ...solved, status: "Solving", routes: [], unassigned: [] })).toContain("Planning the day");
    expect(view({ ...solved, status: "Failed", error: "the solver stopped" })).toContain("Could not plan: the solver stopped");
    const proposal = view(solved);
    expect(proposal).toContain("1 job placed");
    expect(proposal).toContain("Alice Smith");
    expect(proposal).toContain("FSWO-1 · Acme");
    expect(proposal).toContain("estimated travel");
    expect(proposal).toContain("SKILL_CONSTRAINT");
    expect(proposal).toContain("Apply the plan");
    expect(view(solved, null, false)).not.toContain("Apply the plan");
    const applied: Applied = { scheduled: [{ work_order: "w1", appointment: "a1", technician: "t1", start: "2026-11-02T09:00:00Z" }], conflicts: [], changed: [], unassigned: [] };
    expect(view(solved, applied)).toContain("1 visit scheduled");
    expect(view(solved, applied)).not.toContain("Apply the plan");
  });

  it("apply_shows_conflicts_and_changed", () => {
    const applied: Applied = {
      scheduled: [],
      conflicts: [{ work_order: "w1", technician: "t1", reason: "Alice Smith is off (Leave) then" }],
      changed: [{ work_order: "w2" }, { work_order: "w3" }],
      unassigned: [],
    };
    const out = html(<PlanView result={solved} applied={applied} zone="UTC" canApply busy={false} onApply={() => {}} />);
    expect(out).toContain("Not scheduled: in the way");
    expect(out).toContain("Alice Smith is off (Leave) then");
    expect(out).toContain("2 work orders changed since the plan");
  });
});

describe("sharing a position", () => {
  it("sharing_switch_shows_the_consent_text_first", () => {
    const out = html(<ConsentDialog text="Your phone's position is shared with dispatch while you share." busy={false} onAgree={() => {}} onCancel={() => {}} />);
    expect(out).toContain('role="dialog"');
    expect(out.indexOf("Your phone&#x27;s position is shared with dispatch")).toBeGreaterThan(-1);
    expect(out.indexOf("shared with dispatch")).toBeLessThan(out.indexOf("I agree and share"));
    expect(out).toContain("Not now");
  });

  it("says whether it is on, until when, and what waits to be sent", () => {
    expect(html(<SharingState until={null} zone="UTC" waiting={0} />)).toContain("Not sharing");
    const on = html(<SharingState until="2026-11-02T20:00:00Z" zone="UTC" waiting={3} />);
    expect(on).toMatch(/Sharing until (20:00|8:00 PM)/);
    expect(on).toContain("3 positions waiting to be sent");
  });
});
