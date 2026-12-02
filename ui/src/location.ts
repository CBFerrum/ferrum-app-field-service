// Where this phone is, sent to Maps while the technician has switched sharing on and the page is open (Maps' design, §2.8 C).
// Points wait on the phone when there is no connection, are sent every half minute or ten at a time, and are dropped when a
// day old: where someone was yesterday is nobody's business. Maps says "off" with a 409; from then on nothing is watched and
// nothing is kept.

import { api, ApiError } from "@ferrum/client";
import { unreachable } from "./offline";

export interface Point {
  lat: number;
  lng: number;
  /** RFC 3339: when the phone was there, not when it was sent. */
  at: string;
  accuracy_m?: number;
  speed_mps?: number;
  heading?: number;
}

type Store = Pick<Storage, "getItem" | "setItem" | "removeItem">;

export const KEY = "fs.positions";
/** A point older than this is dropped, sent or not. */
export const MAX_AGE_MS = 24 * 3_600_000;
/** Sent every this long, or when this many wait. */
export const EVERY_MS = 30_000;
export const BATCH = 10;
/** Maps keeps at most this many in one post; a longer queue goes in several. */
const MAX_POST = 100;

function store(): Store | null {
  try {
    return localStorage;
  } catch {
    return null;
  }
}

/** What waits on this phone, oldest first. */
export function queued(at: Store | null = store()): Point[] {
  try {
    const kept = JSON.parse(at?.getItem(KEY) ?? "[]");
    return Array.isArray(kept) ? kept.filter((p) => p && typeof p.lat === "number" && typeof p.lng === "number" && typeof p.at === "string") : [];
  } catch {
    return [];
  }
}

function keep(points: Point[], at: Store | null) {
  try {
    if (points.length) at?.setItem(KEY, JSON.stringify(points));
    else at?.removeItem(KEY);
  } catch {
    // A phone that refuses storage sends what it can and keeps nothing.
  }
}

/** The points no older than a day at `now`. */
export const fresh = (points: Point[], now: number): Point[] => points.filter((p) => now - Date.parse(p.at) <= MAX_AGE_MS && Date.parse(p.at) <= now + 60_000);

/** Adds a point to the queue (older ones past a day dropped), and says how many wait. */
export function enqueue(point: Point, now: number = Date.now(), at: Store | null = store()): number {
  const all = fresh([...queued(at), point], now);
  keep(all, at);
  return all.length;
}

/** Forgets everything that waits (Maps said sharing is off). */
export function forget(at: Store | null = store()) {
  keep([], at);
}

/** What one send came to: all gone, some waiting (no connection, or more than one post's worth), or Maps said off. */
export type Sent = "sent" | "waiting" | "off";

export type Post = (body: { tracker: string; points: Point[] }) => Promise<unknown>;

/** The server's own: `POST /api/app/maps/positions`. */
export const post: Post = (body) => api.post("/api/app/maps/positions", body);

/** Sends what waits, a post at a time, taking each batch off the queue only once Maps has it. A 409 (off) empties the queue
 *  and stops; no connection leaves it as it is; any other refusal (a point out of range) drops that batch so one bad point
 *  does not hold the rest. */
export async function flush(tracker: string, send: Post = post, now: number = Date.now(), at: Store | null = store()): Promise<Sent> {
  for (;;) {
    const all = fresh(queued(at), now);
    keep(all, at);
    if (!all.length) return "sent";
    const batch = all.slice(0, MAX_POST);
    try {
      await send({ tracker, points: batch });
    } catch (e) {
      if (e instanceof ApiError && e.status === 409) {
        forget(at);
        return "off";
      }
      if (unreachable(e) || (e instanceof ApiError && e.status === 429)) return "waiting";
      keep(all.slice(batch.length), at);
      continue;
    }
    keep(all.slice(batch.length), at);
  }
}

/** Whether a flush is due: ten wait, or the oldest has waited half a minute. */
export function due(points: Point[], lastSent: number, now: number): boolean {
  return points.length >= BATCH || (points.length > 0 && now - lastSent >= EVERY_MS);
}

/** Watches the phone's position while the page is open; the returned function stops it. */
export function watch(onPoint: (p: Point) => void, geo: Pick<Geolocation, "watchPosition" | "clearWatch"> | undefined = typeof navigator === "undefined" ? undefined : navigator.geolocation): () => void {
  if (!geo) return () => {};
  const id = geo.watchPosition(
    (pos) =>
      onPoint({
        lat: pos.coords.latitude,
        lng: pos.coords.longitude,
        at: new Date(pos.timestamp).toISOString(),
        ...(pos.coords.accuracy != null ? { accuracy_m: pos.coords.accuracy } : {}),
        ...(pos.coords.speed != null ? { speed_mps: pos.coords.speed } : {}),
        ...(pos.coords.heading != null ? { heading: pos.coords.heading } : {}),
      }),
    () => {},
    { enableHighAccuracy: true, maximumAge: 10_000, timeout: 30_000 },
  );
  return () => geo.clearWatch(id);
}
