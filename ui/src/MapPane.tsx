// The board on a map: the jobs still waiting, and the technicians who share their position, drawn with the kit's map beside the
// same places as a list (which is the keyboard and screen-reader way in). Offered only where the board says it knows positions
// (`board.positions`: the Maps connector is installed and the person plans).

import { isolate, t as tr } from "@ferrum/client";
import { MapView, type MapMarker } from "@ferrum/kit";
import type { Board } from "./board";
import { clock } from "./time";

/** The places the map shows: each waiting job with a place, and each technician whose position is known. */
export function markers(board: Board): MapMarker[] {
  const lane = (id: string) => board.technicians.find((l) => l.technician === id)?.technician_name ?? tr("Technician");
  const jobs: MapMarker[] = board.unscheduled
    .filter((j) => j.site)
    .map((j) => ({
      id: `job:${j.work_order}`,
      lat: Number(j.site!.latitude),
      lng: Number(j.site!.longitude),
      label: `${j.number} · ${j.customer_name}`,
      kind: "job" as const,
      status: j.priority ?? undefined,
    }));
  const people: MapMarker[] = (board.positions ?? []).map((p) => ({
    id: `person:${p.technician}`,
    lat: p.lat,
    lng: p.lng,
    label: lane(p.technician),
    kind: "person" as const,
    status: tr("at {time}", { time: clock(Date.parse(p.at), board.time_zone) }),
  }));
  return [...jobs, ...people];
}

/** Whether the board can show a map and plan the day at all. */
export const canMap = (board: Board | undefined): boolean => !!board && board.positions !== undefined;

/** The toggle in the board's toolbar: nothing where the board has no `positions` key. */
export function MapToggle({ board, on, onToggle }: { board: Board | undefined; on: boolean; onToggle: () => void }) {
  if (!canMap(board)) return null;
  return (
    <button type="button" className="btn btn-default btn-md" aria-pressed={on} onClick={onToggle}>
      {tr("Map")}
    </button>
  );
}

export function MapPane({ board, selected, onSelect }: { board: Board; selected?: string | null; onSelect?: (id: string) => void }) {
  const shown = markers(board);
  return (
    <section className="fs-map" aria-label={tr("Map")}>
      <MapView markers={shown} selected={selected} onSelect={onSelect} />
      {shown.length === 0 && <p className="faint">{isolate(tr("Nothing to show yet: waiting jobs need a place, and technicians share their position from their day."))}</p>}
    </section>
  );
}
