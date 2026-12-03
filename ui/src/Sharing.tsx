// A technician's switch for sharing their position (Maps' consent rules): the consent text is shown first and the switch turns on
// only from "I agree and share"; the person's own phone shares while this page is open, its points waiting on the phone when
// there is no connection (location.ts). Nothing shows where Maps is not installed.

import { useQuery } from "@tanstack/react-query";
import { useEffect, useRef, useState } from "react";
import { api, isolate, t as tr } from "@ferrum/client";
import { Alert, Button, Icon, toast } from "@ferrum/kit";
import { consentText, reason, shareLocation } from "./api";
import { clock } from "./time";
import { enqueue, due, flush, queued, watch } from "./location";

/** What this phone remembers of its own sharing, between page loads. */
const KEY = "fs.sharing";
export interface Kept {
  tracker: string;
  /** RFC 3339: when Maps turns it off by itself. */
  until: string;
}

export function kept(now: number = Date.now(), at: Pick<Storage, "getItem"> | null = (() => { try { return localStorage; } catch { return null; } })()): Kept | null {
  try {
    const k = JSON.parse(at?.getItem(KEY) ?? "null") as Kept | null;
    return k && typeof k.tracker === "string" && Date.parse(k.until) > now ? k : null;
  } catch {
    return null;
  }
}

function remember(k: Kept | null) {
  try {
    if (k) localStorage.setItem(KEY, JSON.stringify(k));
    else localStorage.removeItem(KEY);
  } catch {
    // Refused storage: the switch works for this page only.
  }
}

/** The consent text, first, and the two answers. Nothing is switched on from here until "I agree and share". */
export function ConsentDialog({ text, busy, onAgree, onCancel }: { text: string; busy: boolean; onAgree: () => void; onCancel: () => void }) {
  return (
    <div role="dialog" aria-modal="true" aria-label={tr("Share my position")} className="fs-consent">
      <h2>{tr("Share my position")}</h2>
      <p className="fs-consent-text">{isolate(text)}</p>
      <div className="fs-consent-actions">
        <Button variant="primary" loading={busy} onClick={onAgree}>
          {tr("I agree and share")}
        </Button>
        <Button onClick={onCancel}>{tr("Not now")}</Button>
      </div>
    </div>
  );
}

/** The state of the switch in words. */
export function SharingState({ until, zone, waiting }: { until: string | null; zone: string; waiting: number }) {
  if (!until) return <span>{tr("Not sharing")}</span>;
  return (
    <span>
      {tr("Sharing until {time}", { time: clock(Date.parse(until), zone) })}
      {waiting > 0 && <span className="faint"> · {waiting === 1 ? tr("1 position waiting to be sent") : tr("{n} positions waiting to be sent", { n: waiting })}</span>}
    </span>
  );
}

export function SharingSwitch({ technician, zone }: { technician: string; zone: string }) {
  const consent = useQuery({ queryKey: ["fs", "consent"], queryFn: ({ signal }) => consentText(signal), retry: false, staleTime: 10 * 60_000 });
  const [mine, setMine] = useState<Kept | null>(() => kept());
  const [asking, setAsking] = useState(false);
  const [busy, setBusy] = useState(false);
  const [failed, setFailed] = useState<string | null>(null);
  const [waiting, setWaiting] = useState(() => queued().length);
  const last = useRef(0);

  // While it is on, the phone is watched and its points sent every half minute (or ten at a time); Maps saying off ends it.
  useEffect(() => {
    if (!mine) return;
    const stop = watch((p) => {
      setWaiting(enqueue(p));
      if (due(queued(), last.current, Date.now())) void send();
    });
    const every = setInterval(() => void send(), 30_000);
    async function send() {
      last.current = Date.now();
      const sent = await flush(mine!.tracker);
      setWaiting(queued().length);
      if (sent === "off") {
        remember(null);
        setMine(null);
      }
    }
    return () => {
      stop();
      clearInterval(every);
    };
  }, [mine]);

  if (consent.isPending || consent.isError || !consent.data) return null;

  const turn = async (on: boolean) => {
    setBusy(true);
    setFailed(null);
    try {
      const done = await shareLocation(technician, on, on ? consent.data.version : undefined);
      if (on && done.sharing === "On" && done.sharing_until) {
        const doc = await api.get<{ fsm_tracker: string | null }>(`/api/v1/Technician/${technician}`, { fields: "fsm_tracker" });
        const k = doc.fsm_tracker ? { tracker: doc.fsm_tracker, until: done.sharing_until } : null;
        remember(k);
        setMine(k);
      } else {
        remember(null);
        setMine(null);
      }
      setAsking(false);
    } catch (e) {
      setFailed(reason(e));
      toast(reason(e), "error");
    } finally {
      setBusy(false);
    }
  };

  return (
    <section className="fs-sharing" aria-label={tr("Share my position")}>
      <Icon name="map" />
      <SharingState until={mine?.until ?? null} zone={zone} waiting={waiting} />
      <button type="button" className="btn btn-default btn-md" disabled={busy} onClick={() => (mine ? void turn(false) : setAsking(true))}>
        {mine ? tr("Stop sharing") : tr("Share my position")}
      </button>
      {failed && <Alert tone="error">{isolate(failed)}</Alert>}
      {asking && !mine && <ConsentDialog text={consent.data.text} busy={busy} onAgree={() => void turn(true)} onCancel={() => setAsking(false)} />}
    </section>
  );
}
