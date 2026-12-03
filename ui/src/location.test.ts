import { describe, expect, it } from "vitest";
import { ApiError } from "@ferrum/client";
import { BATCH, due, enqueue, EVERY_MS, flush, forget, fresh, type Point, queued, watch } from "./location";

function memory() {
  const map = new Map<string, string>();
  return { getItem: (k: string) => map.get(k) ?? null, setItem: (k: string, v: string) => void map.set(k, v), removeItem: (k: string) => void map.delete(k) };
}

const now = Date.parse("2026-11-02T10:00:00Z");
const hoursAgo = (h: number): Point => ({ lat: 51.5, lng: -0.12, at: new Date(now - h * 3_600_000).toISOString() });

describe("a phone's positions", () => {
  it("positions_queue_offline_and_drop_after_24h: wait without a connection, and a day old is dropped", async () => {
    const at = memory();
    enqueue(hoursAgo(25), now, at);
    expect(queued(at)).toEqual([]);
    enqueue(hoursAgo(3), now, at);
    enqueue(hoursAgo(0), now, at);
    expect(queued(at)).toHaveLength(2);
    // No connection: everything stays, in order, and nothing is lost.
    const sent: Point[][] = [];
    expect(await flush("t1", () => Promise.reject(new TypeError("offline")), now, at)).toBe("waiting");
    expect(queued(at)).toHaveLength(2);
    // The connection is back a day later than the oldest point: it is gone, the newer one goes.
    const later = now + 22 * 3_600_000;
    expect(await flush("t1", async (b) => void sent.push(b.points), later, at)).toBe("sent");
    expect(sent.map((b) => b.length)).toEqual([1]);
    expect(queued(at)).toEqual([]);
  });

  it("sends a long queue in several posts and takes a batch off only once Maps has it", async () => {
    const at = memory();
    for (let i = 0; i < 130; i++) enqueue({ lat: 51.5, lng: -0.12, at: new Date(now - i * 1000).toISOString() }, now, at);
    let posts = 0;
    const result = await flush(
      "t1",
      async () => {
        posts += 1;
        if (posts === 2) throw new TypeError("dropped");
      },
      now,
      at,
    );
    expect(result).toBe("waiting");
    expect(queued(at)).toHaveLength(30);
  });

  it("409_off_stops_watching: Maps saying off empties the queue and ends the sending", async () => {
    const at = memory();
    enqueue(hoursAgo(0), now, at);
    enqueue(hoursAgo(1), now, at);
    expect(await flush("t1", () => Promise.reject(new ApiError(409, "conflict", "off")), now, at)).toBe("off");
    expect(queued(at)).toEqual([]);
    // The watch is stopped by the function it returns.
    let cleared: number | null = null;
    const stop = watch(() => {}, { watchPosition: () => 7, clearWatch: (id: number) => void (cleared = id) });
    stop();
    expect(cleared).toBe(7);
  });

  it("a refused point does not hold the rest back", async () => {
    const at = memory();
    enqueue(hoursAgo(0), now, at);
    expect(await flush("t1", () => Promise.reject(new ApiError(400, "invalid", "out of range")), now, at)).toBe("sent");
    expect(queued(at)).toEqual([]);
    forget(at);
  });

  it("is due when ten wait or the half minute has passed", () => {
    expect(due([], 0, now)).toBe(false);
    expect(due([hoursAgo(0)], now - 1000, now)).toBe(false);
    expect(due([hoursAgo(0)], now - EVERY_MS, now)).toBe(true);
    expect(due(Array.from({ length: BATCH }, () => hoursAgo(0)), now, now)).toBe(true);
    expect(fresh([hoursAgo(30), hoursAgo(1)], now)).toHaveLength(1);
  });
});
