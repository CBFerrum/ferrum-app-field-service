//! Field Service with Maps (the `field_service_maps` package, Maps' operations through `uses` and `Kernel::call_tx`): job
//! sites found on the map when work orders and equipment are saved, the day planned into routes by Maps' solver and applied
//! visit by visit, technicians' positions shared with their own consent, and customers following their technician.
//!
//! Everything here is a no-op when the package is not installed (`installed`), and nothing in it ever fails a save, a
//! set-off or an arrival because Maps said no: a refused call leaves nothing of itself (`call_tx` puts a savepoint around
//! it), is logged, and the work goes on as it did without Maps.

use crate::appointment;
use crate::dispatch::{self, Tech};
use crate::logic::{self, Ts};
use crate::setup::{Settings, point};
use crate::{child_table, notify, require_dispatcher, stored, ts, ts_value};
use async_trait::async_trait;
use chrono::{Duration, NaiveDate, Utc};
use ferrum_domain::util::{elevated, get, id, rows, s, set, sys};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::outbox::Event;
use ferrum_kernel::{Ctx, Doc, DocHook, Error, EventSink, HookCtx, Kernel, Result, Tx};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use uuid::Uuid;

pub(crate) const PACKAGE: &str = "field_service_maps";

/// Maps' operations, each declared in `packages/field_service_maps/package.yaml` (`uses`) at the versions built for.
const REQUEST_CREATE: &str = "maps.map_request.create";
const REQUEST_READ: &str = "maps.map_request.read";
const PLAN_CREATE: &str = "maps.route_plan.create";
const PLAN_READ: &str = "maps.route_plan.read";
const TRACKER_CREATE: &str = "maps.location_tracker.create";
const TRACKER_SWITCH: &str = "maps.location_tracker.switch";
const TRACKER_LIST: &str = "maps.location_tracker.list";
const SHARE_CREATE: &str = "maps.location_share.create";
const STOP_DONE: &str = "maps.location_share.stop_done";
const SHARE_END: &str = "maps.location_share.end";

/// The topics of Maps' events this connector listens for.
const REQUEST_DONE: &str = "maps.request.done";
const ETA_CHANGED: &str = "maps.share.eta_changed";

/// The most work orders and technicians one plan holds (Maps refuses more).
const MAX_JOBS: usize = 500;

/// Whether the workspace behind `ctx` installed the connector.
pub(crate) fn installed(ctx: &Ctx) -> bool {
    ctx.schema.packages.iter().any(|p| p == PACKAGE)
}

/// Maps' operation `capability` as Field Service, for `ctx`'s person, in `tx`, once per `key` (none for a query, which
/// answers as `ctx`: the engine's when this app asks it as `elevated`).
async fn call(k: &Kernel, ctx: &Ctx, tx: &mut Tx, capability: &str, input: Value, key: Option<String>) -> Result<Value> {
    let mut inv = Invocation::new(capability, input);
    if let Some(key) = key {
        inv = inv.key(key);
    }
    Ok(k.call_tx(&notify::handle(k)?, ctx, tx, &inv).await?.result)
}

/// A text field of a JSON object answered by Maps (a `Doc` is read with `s`).
fn vs<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn uuid(v: &Value, field: &str) -> Option<Uuid> {
    v.get(field).and_then(Value::as_str).and_then(|x| x.parse().ok())
}

fn sha(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// The one Field Service Settings record (or an empty one before it exists).
async fn settings_doc(k: &Kernel, ctx: &Ctx, tx: &mut Tx) -> Result<Doc> {
    let found = k.find_tx(&sys(ctx), tx, "FieldServiceSettings", &[], None, 1).await?;
    match found.first().and_then(|f| id(f, "id")) {
        Some(sid) => k.get_tx(&sys(ctx), tx, "FieldServiceSettings", sid, false).await,
        None => Ok(Doc::new()),
    }
}

fn flag(doc: &Doc, key: &str, default: bool) -> bool {
    doc.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn number(v: Option<&Value>) -> Option<Decimal> {
    match v {
        Some(Value::Null) | None => None,
        Some(v) => Some(crate::erp::decimal(v)),
    }
}

fn degrees(v: f64) -> Value {
    json!(format!("{v:.6}"))
}

// ───────────────────────────── A. Finding an address ─────────────────────────────

/// A work order's or a piece of equipment's address, found on the map: asked of Maps once per address when a saved record
/// has an address and no coordinates (or an address changed since Maps placed it), and never over coordinates a person
/// typed or dragged (`fsm_located` empty). The answer lands later (`Sink`).
pub(crate) struct Locate;

#[async_trait]
impl DocHook for Locate {
    fn name(&self) -> &'static str {
        "field-service.locate"
    }

    fn fills(&self) -> &'static [&'static str] {
        &["fsm_located", "fsm_geocode_request", "fsm_address_digest"]
    }

    /// Coordinates changed through a save are a person's (Maps' answer is written by the engine, beside a save): they are
    /// typed coordinates from then on, which no later answer overwrites.
    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        let Some(old) = stored(hc, doc).await? else { return Ok(()) };
        let moved = |k: &str| number(doc.get(k)) != number(old.get(k));
        if moved("latitude") || moved("longitude") {
            set(doc, "fsm_located", Value::Null);
            set(doc, "fsm_geocode_request", Value::Null);
            set(doc, "fsm_address_digest", Value::Null);
        }
        Ok(())
    }

    async fn after_save(&self, hc: &mut HookCtx<'_>, doc: &Doc, _old: Option<&Doc>) -> Result<()> {
        let Some(record) = id(doc, "id") else { return Ok(()) };
        let entity = hc.entity.def.name.clone();
        let Some(address) = s(doc, "site_address").map(str::trim).filter(|a| !a.is_empty()) else { return Ok(()) };
        let digest = sha(&address.to_lowercase());
        let has_place = number(doc.get("latitude")).is_some() && number(doc.get("longitude")).is_some();
        // Typed or dragged coordinates (nothing says Maps placed them) are left alone; a placed or pending address is asked
        // again only when it changed.
        let ask = match s(doc, "fsm_located") {
            None => !has_place,
            Some(_) => s(doc, "fsm_address_digest") != Some(digest.as_str()),
        };
        if !ask || !flag(&settings_doc(hc.kernel, hc.ctx, hc.tx).await?, "fsm_geocode", true) {
            return Ok(());
        }
        let input = json!({"values": {"kind": "Geocode", "query": address, "subject_entity": entity, "subject_id": record.to_string()}});
        match call(hc.kernel, hc.ctx, hc.tx, REQUEST_CREATE, input, Some(format!("geocode:{record}:{digest}"))).await {
            Ok(made) => {
                let Some(request) = uuid(&made, "id") else { return Ok(()) };
                let mut v = Doc::new();
                v.insert("fsm_geocode_request".into(), json!(request.to_string()));
                v.insert("fsm_address_digest".into(), json!(digest));
                v.insert("fsm_located".into(), json!("Pending"));
                hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, &entity, record, v).await
            }
            Err(e) => {
                tracing::warn!(%entity, %record, "Maps would not find the address: {e}");
                Ok(())
            }
        }
    }
}

/// Maps' answers: an address found lands on its record (only when it is still the question asked last: a newer address
/// wins), and an arrival estimate moved lands on its appointment. Told at least once, so each writes what a second time
/// writes again.
pub(crate) struct Sink;

#[async_trait]
impl EventSink for Sink {
    fn name(&self) -> &'static str {
        "field-service.maps"
    }

    async fn on_event(&self, k: &Kernel, ev: &Event) -> Result<()> {
        if ev.topic != REQUEST_DONE && ev.topic != ETA_CHANGED {
            return Ok(());
        }
        let schema = k.registry.schema(ev.tenant_id).await?;
        if !schema.packages.iter().any(|p| p == PACKAGE) {
            return Ok(());
        }
        let ctx = Ctx::system(ev.tenant_id, schema);
        let subject = (ev.payload.get("subject_entity").and_then(Value::as_str), uuid(&ev.payload, "subject_id"));
        let mut tx = k.db.tenant_tx(ev.tenant_id).await?;
        match (ev.topic.as_str(), subject) {
            (REQUEST_DONE, (Some(entity @ ("ServiceWorkOrder" | "CustomerEquipment")), Some(record))) => {
                if let Some(request) = uuid(&ev.payload, "request") {
                    located(k, &ctx, &mut tx, entity, record, request).await?;
                }
            }
            (ETA_CHANGED, (Some("ServiceAppointment"), Some(appointment))) => {
                if let (Some(eta), Some(by)) = (ev.payload.get("eta").and_then(Value::as_str), ev.payload.get("source").and_then(Value::as_str)) {
                    let mut v = Doc::new();
                    v.insert("fsm_eta".into(), json!(eta));
                    v.insert("fsm_eta_source".into(), json!(by));
                    // An appointment deleted since is nobody's to tell.
                    if k.get_tx(&sys(&ctx), &mut tx, "ServiceAppointment", appointment, true).await.is_ok() {
                        k.set_values_tx(&sys(&ctx), &mut tx, "ServiceAppointment", appointment, v).await?;
                    }
                }
            }
            _ => return Ok(()),
        }
        tx.commit().await?;
        Ok(())
    }
}

/// Maps' answer to `request` on the record that asked, if it is still waiting for that very answer.
async fn located(k: &Kernel, ctx: &Ctx, tx: &mut Tx, entity: &str, record: Uuid, request: Uuid) -> Result<()> {
    // The record is locked, so a save of a newer address and this answer are told apart.
    let Ok(row) = k.get_tx(&sys(ctx), tx, entity, record, true).await else { return Ok(()) };
    if s(&row, "fsm_geocode_request") != Some(request.to_string().as_str()) {
        return Ok(());
    }
    let answer = call(k, &elevated(ctx), tx, REQUEST_READ, json!({"id": request.to_string()}), None).await?;
    let mut v = Doc::new();
    match (vs(&answer, "status"), answer.pointer("/result/results/0")) {
        (Some("Done"), Some(first)) if first.get("lat").and_then(Value::as_f64).is_some() && first.get("lng").and_then(Value::as_f64).is_some() => {
            v.insert("latitude".into(), degrees(first["lat"].as_f64().unwrap_or_default()));
            v.insert("longitude".into(), degrees(first["lng"].as_f64().unwrap_or_default()));
            v.insert("fsm_located".into(), json!("Located"));
        }
        (Some("Queued"), _) => return Ok(()),
        _ => {
            v.insert("fsm_located".into(), json!("Not Found"));
        }
    }
    k.set_values_tx(&sys(ctx), tx, entity, record, v).await
}

// ───────────────────────────── C. Sharing a position ─────────────────────────────

/// `share_location` on a technician: only the technician's own, after reading Maps' consent text.
pub(crate) struct Sharing;

#[async_trait]
impl DocHook for Sharing {
    fn name(&self) -> &'static str {
        "field-service.sharing"
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> Result<Option<Value>> {
        if name != "share_location" {
            return Ok(None);
        }
        let tech = id(doc, "id").ok_or_else(|| Error::internal("technician without id"))?;
        // Nobody else's phone is switched on by anyone: the person is the signed-in caller, checked here and again by Maps.
        if s(doc, "user_email").map(str::to_lowercase) != Some(hc.ctx.email.to_lowercase()) || hc.ctx.email.is_empty() {
            return Err(Error::Forbidden("only the technician can share their own position".into()));
        }
        let on = params.get("on").and_then(Value::as_bool).unwrap_or(false);
        let tracker = match id(doc, "fsm_tracker") {
            Some(t) => t,
            None => {
                let input = json!({"values": {"label": s(doc, "technician_name").unwrap_or("Technician"), "kind": "Phone",
                                              "subject_entity": "Technician", "subject_id": tech.to_string()}});
                let made = call(hc.kernel, hc.ctx, hc.tx, TRACKER_CREATE, input, Some(format!("tracker:Technician:{tech}"))).await?;
                let t = uuid(&made, "id").ok_or_else(|| Error::internal("Maps answered without the tracker's id"))?;
                let mut v = Doc::new();
                v.insert("fsm_tracker".into(), json!(t.to_string()));
                hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, "Technician", tech, v).await?;
                t
            }
        };
        let mut switch = json!({"on": on});
        if let Some(version) = params.get("consent_version").filter(|v| !v.is_null()) {
            switch["consent_version"] = version.clone();
        }
        let minute = Utc::now().format("%Y-%m-%dT%H:%M");
        let done = call(
            hc.kernel,
            hc.ctx,
            hc.tx,
            TRACKER_SWITCH,
            json!({"id": tracker.to_string(), "params": switch}),
            Some(format!("switch:{tracker}:{on}:{minute}")),
        )
        .await?;
        Ok(Some(json!({"sharing": done.get("sharing"), "sharing_until": done.get("sharing_until")})))
    }
}

// ───────────────────────────── D. On the way ─────────────────────────────

/// Whether the technician's tracker (found by what it is the position of) is sharing now.
async fn sharing_now(k: &Kernel, ctx: &Ctx, tx: &mut Tx, technician: Uuid) -> Result<bool> {
    // A query answers as its caller, and a technician reads no trackers: asked as the engine, for this one technician, and
    // only whether it is on leaves.
    let input = json!({"filters": [["subject_entity", "=", "Technician"], ["subject_id", "=", technician.to_string()]], "limit": 1});
    let found = call(k, &elevated(ctx), tx, TRACKER_LIST, input, None).await?;
    Ok(found.as_array().and_then(|l| l.first()).is_some_and(|t| vs(t, "sharing") == Some("On")))
}

/// The customer's link for a visit just set off for: a share to the work order's place from the technician's tracker, once
/// per appointment, and its link kept on the appointment. Nothing (today's email) when the technician is not sharing, the
/// work order has no place, the switch is off, or Maps refuses.
pub(crate) async fn share_for(k: &Kernel, ctx: &Ctx, tx: &mut Tx, appointment: &Doc, wo: &Doc) -> Option<String> {
    if !installed(ctx) {
        return None;
    }
    match try_share(k, ctx, tx, appointment, wo).await {
        Ok(link) => link,
        Err(e) => {
            tracing::warn!(%e, "Maps would not share the visit");
            None
        }
    }
}

async fn try_share(k: &Kernel, ctx: &Ctx, tx: &mut Tx, appointment: &Doc, wo: &Doc) -> Result<Option<String>> {
    let Some(appt) = id(appointment, "id") else { return Ok(None) };
    if !flag(&settings_doc(k, ctx, tx).await?, "fsm_share_on_travel", true) {
        return Ok(None);
    }
    let Some((lat, lng)) = point(wo, "latitude", "longitude") else { return Ok(None) };
    // The first of the visit's technicians who is sharing.
    let mut tracker = None;
    for r in rows(appointment, "technicians") {
        let Some(t) = id(&r, "technician") else { continue };
        let tech = get(k, &sys(ctx), tx, "Technician", t).await?;
        if let Some(tr) = id(&tech, "fsm_tracker")
            && sharing_now(k, ctx, tx, t).await?
        {
            tracker = Some(tr);
            break;
        }
    }
    let Some(tracker) = tracker else { return Ok(None) };
    let until = ts(appointment, "scheduled_end").unwrap_or_else(Utc::now).max(Utc::now()) + Duration::hours(2);
    let stop = json!({"ref": appt.to_string(), "label": "Your visit", "place": {"lat": lat.to_string().parse::<f64>().unwrap_or_default(), "lng": lng.to_string().parse::<f64>().unwrap_or_default()}, "minutes": 0});
    let values = json!({"tracker": tracker.to_string(), "subject_entity": "ServiceAppointment", "subject_id": appt.to_string(),
                        "expires_at": ts_value(until), "stops": [stop]});
    let made = call(k, ctx, tx, SHARE_CREATE, json!({"values": values}), Some(format!("share:ServiceAppointment:{appt}"))).await?;
    let Some(share) = uuid(&made, "id") else { return Ok(None) };
    let link = made.get("stops").and_then(Value::as_array).and_then(|l| l.first()).and_then(|x| vs(x, "link")).filter(|l| !l.is_empty()).map(str::to_string);
    let mut v = Doc::new();
    v.insert("fsm_share".into(), json!(share.to_string()));
    v.insert("fsm_share_link".into(), json!(link));
    k.set_values_tx(&sys(ctx), tx, "ServiceAppointment", appt, v).await?;
    Ok(link)
}

/// The technician arrived: the visit's stop is done, and the share ends with it.
pub(crate) async fn arrived(k: &Kernel, ctx: &Ctx, tx: &mut Tx, appointment: Uuid) {
    finish(k, ctx, tx, appointment, true).await
}

/// The visit will not happen (cancelled, completed, abandoned): its share ends and its link opens nothing.
pub(crate) async fn ended(k: &Kernel, ctx: &Ctx, tx: &mut Tx, appointment: Uuid) {
    finish(k, ctx, tx, appointment, false).await
}

async fn finish(k: &Kernel, ctx: &Ctx, tx: &mut Tx, appointment: Uuid, stop: bool) {
    if !installed(ctx) {
        return;
    }
    let done = async {
        let appt = get(k, &sys(ctx), tx, "ServiceAppointment", appointment).await?;
        let Some(share) = id(&appt, "fsm_share") else { return Ok(()) };
        let (capability, input, key) = if stop {
            (STOP_DONE, json!({"id": share.to_string(), "params": {"ref": appointment.to_string()}}), format!("stop:{share}:{appointment}"))
        } else {
            (SHARE_END, json!({"id": share.to_string()}), format!("end:{share}"))
        };
        call(k, ctx, tx, capability, input, Some(key)).await.map(|_| ())
    }
    .await;
    if let Err(e) = done {
        tracing::warn!(%appointment, %e, "Maps would not end the visit's share");
    }
}

// ───────────────────────────── the board's positions ─────────────────────────────

/// Where the technicians who share are now, for a dispatcher's board: `[{technician, lat, lng, at}]`, nothing else of a
/// tracker. Asked as the engine for the technicians' trackers only, once the caller is found to be a dispatcher (the board
/// itself answers a technician only their own lane, and no positions).
pub(crate) async fn positions(k: &Kernel, ctx: &Ctx, tx: &mut Tx) -> Value {
    let input = json!({"filters": [["subject_entity", "=", "Technician"], ["sharing", "=", "On"]], "limit": 200});
    match call(k, &elevated(ctx), tx, TRACKER_LIST, input, None).await {
        Ok(list) => Value::Array(
            list.as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| {
                    let at = t.get("latest").filter(|l| l.is_object())?;
                    Some(json!({"technician": t.get("subject_id"), "lat": at.get("lat"), "lng": at.get("lng"), "at": at.get("at")}))
                })
                .collect(),
        ),
        Err(e) => {
            tracing::warn!(%e, "Maps would not say where the technicians are");
            Value::Array(Vec::new())
        }
    }
}

// ───────────────────────────── B. Planning the day ─────────────────────────────

/// `plan_day`, `plan_result` and `apply_plan` on Field Service Settings.
pub(crate) struct Planning;

fn day_param(params: &Value) -> Result<NaiveDate> {
    let text = params.get("date").and_then(Value::as_str).ok_or_else(|| Error::field("date", "choose the day to plan"))?;
    NaiveDate::parse_from_str(text.trim().get(..10).unwrap_or_default(), "%Y-%m-%d").map_err(|_| Error::field("date", "use the format YYYY-MM-DD"))
}

fn text_id(params: &Value, field: &str) -> Result<Uuid> {
    params.get(field).and_then(Value::as_str).and_then(|x| x.trim().parse().ok()).ok_or_else(|| Error::field(field, "is not a plan id"))
}

#[async_trait]
impl DocHook for Planning {
    fn name(&self) -> &'static str {
        "field-service.planning"
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> Result<Option<Value>> {
        Ok(Some(match name {
            "plan_day" => plan_day(hc, doc, params).await?,
            "plan_result" => plan_result(hc, doc, params).await?,
            "apply_plan" => apply_plan(hc, doc, params).await?,
            _ => return Ok(None),
        }))
    }
}

/// One technician as a vehicle of the day's problem: starts and ends at home, works their hours, takes the break.
fn vehicle(t: &Tech, day: NaiveDate, settings: &Doc) -> Option<Value> {
    let (home_lat, home_lng) = t.home?;
    let (from, to) = (logic::local_instant(t.tz, day, 0), logic::local_instant(t.tz, day + Duration::days(1), 0));
    let working = if t.windows.is_empty() { vec![(from, to)] } else { logic::working_intervals(t.tz, &t.windows, from, to) };
    let (shift_from, shift_to) = (working.first()?.0.max(from), working.last()?.1.min(to));
    if shift_to <= shift_from {
        return None;
    }
    let place = json!({"lat": home_lat.to_string().parse::<f64>().ok()?, "lng": home_lng.to_string().parse::<f64>().ok()?});
    let minutes = settings.get("fsm_break_minutes").and_then(Value::as_i64).unwrap_or(30);
    let local = |key: &str, fallback: u32| logic::local_instant(t.tz, day, s(settings, key).and_then(logic::parse_hm).unwrap_or(fallback));
    let (b_from, b_to) = (local("fsm_break_from", 720), local("fsm_break_to", 840));
    let breaks = if minutes > 0 && b_from >= shift_from && b_to <= shift_to && b_to > b_from {
        json!([{"from": ts_value(b_from), "to": ts_value(b_to), "minutes": minutes}])
    } else {
        json!([])
    };
    let mut skills: Vec<String> = t.skills.iter().map(Uuid::to_string).collect();
    if flag(settings, "fsm_respect_territory", true)
        && let Some(terr) = t.territory
    {
        skills.push(format!("territory:{terr}"));
    }
    Some(json!({"ref": t.id.to_string(), "label": t.name, "start": place, "end": place,
                "shift": {"from": ts_value(shift_from), "to": ts_value(shift_to)}, "breaks": breaks, "skills": skills}))
}

async fn plan_day(hc: &mut HookCtx<'_>, doc: &Doc, params: &Value) -> Result<Value> {
    require_dispatcher(hc.ctx, "plan the day")?;
    let settings_id = id(doc, "id").ok_or_else(|| Error::internal("settings without id"))?;
    let day = day_param(params)?;
    let territory = match params.get("territory") {
        Some(Value::String(t)) if !t.trim().is_empty() => Some(t.trim().parse::<Uuid>().map_err(|_| Error::field("territory", "is not a territory id"))?),
        _ => None,
    };
    let settings = Settings::load(hc.kernel, hc.ctx, hc.tx).await?;
    let tz = logic::zone(None, &hc.ctx.schema.timezone);
    let (day_from, day_to) = (logic::local_instant(tz, day, 0), logic::local_instant(tz, day + Duration::days(1), 0));
    let mut skipped = Vec::new();
    let techs = dispatch::technicians(hc.tx, hc.ctx, &settings, territory).await?;
    let mut vehicles = Vec::new();
    let mut kept: Vec<&Tech> = Vec::new();
    for t in &techs {
        match vehicle(t, day, doc) {
            Some(v) => {
                vehicles.push(v);
                kept.push(t);
            }
            None => skipped.push(json!({"technician": t.id.to_string(), "reason": if t.home.is_none() { "no home place" } else { "not working that day" }})),
        }
    }
    // Visits already booked that day are jobs bound to their technician, in exactly their slot.
    let mut jobs: Vec<Value> = Vec::new();
    let booked = dispatch::bookings(hc.tx, hc.ctx, day_from - Duration::days(1), day_to + Duration::days(1), None, None).await?;
    for b in booked.iter().filter(|b| b.busy && kept.iter().any(|t| t.id == b.technician) && b.start >= day_from && b.start < day_to) {
        let Some((lat, lng)) = b.site else { continue };
        jobs.push(json!({"ref": b.appointment.to_string(), "version": 0, "kind": "visit",
                         "place": {"lat": lat.to_string().parse::<f64>().unwrap_or_default(), "lng": lng.to_string().parse::<f64>().unwrap_or_default()},
                         "minutes": (b.end - b.start).num_minutes().max(1),
                         "windows": [{"from": ts_value(b.start), "to": ts_value(b.end)}], "vehicle": b.technician.to_string()}));
    }
    let bound = jobs.len();
    // The work orders waiting to be scheduled, the way the board lists them.
    let orders: Vec<(Uuid, i64, Option<Decimal>, Option<Decimal>, Option<i64>, Option<Ts>, Option<String>, Option<Uuid>)> = sqlx::query_as(
        "select id, version::bigint, latitude, longitude, estimated_duration_minutes, preferred_start, priority, territory from e_service_work_order \
         where tenant_id = $1 and docstatus = 0 and status = 'New' and ($2::uuid is null or territory = $2) \
         order by case priority when 'Urgent' then 0 when 'High' then 1 when 'Medium' then 2 else 3 end, response_due asc nulls last, reported_at, id limit $3",
    )
    .bind(hc.ctx.tenant)
    .bind(territory)
    .bind(MAX_JOBS as i64)
    .fetch_all(&mut **hc.tx)
    .await?;
    let ids: Vec<Uuid> = orders.iter().map(|o| o.0).collect();
    let needs: Vec<(Uuid, Uuid)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select parent_id, skill from {} where tenant_id = $1 and parent_id = any($2) and skill is not null",
        child_table(hc.ctx, "ServiceWorkOrder", "required_skills")?
    )))
    .bind(hc.ctx.tenant)
    .bind(&ids)
    .fetch_all(&mut **hc.tx)
    .await?;
    let window = settings_i64(doc, "fsm_window_minutes", 120);
    for (wo, version, lat, lng, minutes, preferred, priority, terr) in orders {
        let (Some(lat), Some(lng)) = (lat, lng) else {
            skipped.push(json!({"work_order": wo.to_string(), "reason": "no place"}));
            continue;
        };
        let mut skills: Vec<String> = needs.iter().filter(|n| n.0 == wo).map(|n| n.1.to_string()).collect();
        if flag(doc, "fsm_respect_territory", true)
            && let Some(terr) = terr
        {
            skills.push(format!("territory:{terr}"));
        }
        let windows = match preferred {
            Some(p) => json!([{"from": ts_value(p), "to": ts_value(p + Duration::minutes(window))}]),
            None => json!([]),
        };
        jobs.push(json!({"ref": wo.to_string(), "version": version, "kind": "visit",
                         "place": {"lat": lat.to_string().parse::<f64>().unwrap_or_default(), "lng": lng.to_string().parse::<f64>().unwrap_or_default()},
                         "minutes": minutes.unwrap_or(settings.default_duration), "windows": windows, "skills": skills,
                         "priority": priority.unwrap_or_else(|| "Medium".into())}));
    }
    if vehicles.is_empty() || jobs.len() == bound {
        return Err(Error::invalid("nothing to plan: no technician works that day with a home place, or no work order is waiting with a place"));
    }
    let problem = json!({"vehicles": vehicles, "jobs": jobs});
    let key = format!("plan:{day}:{}:{}", territory.map_or("all".to_string(), |t| t.to_string()), sha(&problem.to_string()));
    let values = json!({"plan_date": day.to_string(), "time_zone": tz.name(), "problem": problem,
                        "subject_entity": "FieldServiceSettings", "subject_id": settings_id.to_string()});
    let made = call(hc.kernel, hc.ctx, hc.tx, PLAN_CREATE, json!({"values": values}), Some(key)).await?;
    Ok(json!({"plan": made.get("id"), "skipped": skipped, "jobs": jobs.len() - bound, "technicians": vehicles.len()}))
}

fn settings_i64(doc: &Doc, key: &str, default: i64) -> i64 {
    doc.get(key).and_then(Value::as_i64).filter(|v| *v > 0).unwrap_or(default)
}

/// The plan `params` names, if it is this workspace's plan of Field Service Settings (any other plan Maps holds is not
/// Field Service's to show or apply): read as the engine once the caller is found to be a dispatcher.
async fn own_plan(hc: &mut HookCtx<'_>, doc: &Doc, params: &Value) -> Result<(Uuid, Value)> {
    require_dispatcher(hc.ctx, "plan the day")?;
    let plan = text_id(params, "plan")?;
    let found = call(hc.kernel, &elevated(hc.ctx), hc.tx, PLAN_READ, json!({"id": plan.to_string()}), None).await?;
    let mine = vs(&found, "subject_entity") == Some("FieldServiceSettings") && vs(&found, "subject_id") == id(doc, "id").map(|i| i.to_string()).as_deref();
    if !mine {
        return Err(Error::NotFound("that plan".into()));
    }
    Ok((plan, found))
}

async fn plan_result(hc: &mut HookCtx<'_>, doc: &Doc, params: &Value) -> Result<Value> {
    let (plan, found) = own_plan(hc, doc, params).await?;
    let status = vs(&found, "status").unwrap_or("Queued");
    let result = found.get("result").cloned().unwrap_or(Value::Null);
    let mut people: HashMap<String, String> = HashMap::new();
    let mut numbers: HashMap<String, (String, String)> = HashMap::new();
    let technicians: Vec<(Uuid, String)> =
        sqlx::query_as("select id, technician_name from e_technician where tenant_id = $1").bind(hc.ctx.tenant).fetch_all(&mut **hc.tx).await?;
    people.extend(technicians.into_iter().map(|(i, n)| (i.to_string(), n)));
    let orders: Vec<(Uuid, String, String)> = sqlx::query_as(
        "select id, coalesce(number, ''), coalesce(customer_name, '') from e_service_work_order where tenant_id = $1 and docstatus = 0 and status = 'New'",
    )
    .bind(hc.ctx.tenant)
    .fetch_all(&mut **hc.tx)
    .await?;
    numbers.extend(orders.into_iter().map(|(i, n, c)| (i.to_string(), (n, c))));
    let named = |job: &Value| {
        let r = vs(job, "job").unwrap_or_default();
        let (number, customer) = numbers.get(r).cloned().unwrap_or_default();
        json!({"work_order": r, "number": number, "customer_name": customer})
    };
    let routes: Vec<Value> = result
        .get("routes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|r| {
            let v = vs(r, "vehicle").unwrap_or_default();
            let stops: Vec<Value> = r
                .get("stops")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|st| {
                    let mut o = named(st);
                    for key in ["arrive", "start", "leave", "leg_seconds", "leg_metres"] {
                        o[key] = st.get(key).cloned().unwrap_or(Value::Null);
                    }
                    o
                })
                .collect();
            json!({"technician": v, "technician_name": people.get(v), "stops": stops, "distance_m": r.get("distance_m"), "duration_s": r.get("duration_s")})
        })
        .collect();
    let unassigned: Vec<Value> = result
        .get("unassigned")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|u| {
            let mut o = named(u);
            o["reasons"] = u.get("reasons").cloned().unwrap_or(json!([]));
            o
        })
        .collect();
    Ok(json!({"plan": plan.to_string(), "status": status, "error": found.get("error"), "matrix": result.get("matrix").or_else(|| found.get("matrix_source")),
              "routes": routes, "unassigned": unassigned}))
}

async fn apply_plan(hc: &mut HookCtx<'_>, doc: &Doc, params: &Value) -> Result<Value> {
    let (_plan, found) = own_plan(hc, doc, params).await?;
    if vs(&found, "status") != Some("Done") {
        return Err(Error::invalid("the plan is not solved yet"));
    }
    let jobs: HashMap<String, Value> =
        found.pointer("/problem/jobs").and_then(Value::as_array).into_iter().flatten().filter_map(|j| Some((vs(j, "ref")?.to_string(), j.clone()))).collect();
    let (mut scheduled, mut conflicts, mut changed) = (Vec::new(), Vec::new(), Vec::new());
    for route in found.pointer("/result/routes").and_then(Value::as_array).into_iter().flatten() {
        let Some(technician) = vs(route, "vehicle") else { continue };
        for stop in route.get("stops").and_then(Value::as_array).into_iter().flatten() {
            let Some(job) = vs(stop, "job").and_then(|j| jobs.get(j).map(|v| (j, v))) else { continue };
            // A visit already booked was only a fixed point of the plan.
            if job.1.get("vehicle").is_some_and(|v| !v.is_null()) {
                continue;
            }
            let Ok(wo) = job.0.parse::<Uuid>() else { continue };
            let minutes = job.1.get("minutes").and_then(Value::as_i64).unwrap_or(60).max(1);
            let Some(start) = vs(stop, "start") else { continue };
            sqlx::query("savepoint fs_apply").execute(&mut **hc.tx).await?;
            let outcome: Result<Option<Value>> = async {
                // Locked, so the work order cannot be changed between the check and the visit.
                let row = match hc.kernel.get_tx(&sys(hc.ctx), hc.tx, "ServiceWorkOrder", wo, true).await {
                    Ok(row) => row,
                    Err(Error::NotFound(_)) => return Ok(None),
                    Err(e) => return Err(e),
                };
                let version = row.get("version").and_then(Value::as_i64);
                if s(&row, "status") != Some("New")
                    || row.get("docstatus").and_then(Value::as_i64) != Some(0)
                    || version != job.1.get("version").and_then(Value::as_i64)
                {
                    return Ok(None);
                }
                let end = ferrum_kernel::value::parse_datetime(start).map_err(|m| Error::field("start", m))? + Duration::minutes(minutes);
                let made = appointment::schedule(hc, &row, &json!({"technicians": [technician], "start": start, "end": ts_value(end)})).await?;
                Ok(Some(json!({"work_order": job.0, "appointment": made.get("id"), "technician": technician, "start": start})))
            }
            .await;
            match outcome {
                Ok(Some(done)) => {
                    sqlx::query("release savepoint fs_apply").execute(&mut **hc.tx).await?;
                    scheduled.push(done);
                }
                Ok(None) => {
                    sqlx::raw_sql("rollback to savepoint fs_apply; release savepoint fs_apply").execute(&mut **hc.tx).await?;
                    changed.push(json!({"work_order": job.0}));
                }
                Err(e) => {
                    sqlx::raw_sql("rollback to savepoint fs_apply; release savepoint fs_apply").execute(&mut **hc.tx).await?;
                    conflicts.push(json!({"work_order": job.0, "technician": technician, "reason": e.to_string()}));
                }
            }
        }
    }
    let unassigned = found.pointer("/result/unassigned").cloned().unwrap_or(json!([]));
    Ok(json!({"scheduled": scheduled, "conflicts": conflicts, "changed": changed, "unassigned": unassigned}))
}
