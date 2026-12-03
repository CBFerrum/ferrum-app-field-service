//! Service appointments: visits of one or more technicians. Active appointments (scheduled,
//! dispatched, en route, on site) reserve the technicians' time: the rows carry the slot and a
//! `busy` flag, and an exclusion constraint makes two busy rows of one technician overlapping
//! impossible. Bookings of a technician also queue on an advisory lock first, so a refused one is
//! told which appointment is in the way. The work order's status follows its appointments.

use crate::logic::Ts;
use crate::setup::Settings;
use crate::work_order::{self, OPEN, label};
use crate::{child_table, held_at, is_dispatcher, linked, notify, require_dispatcher, stored, ts, ts_value};
use async_trait::async_trait;
use chrono::{Duration, Utc};
use ferrum_domain::flow::created;
use ferrum_domain::util::{get, id, rows, s, set, sys};
use ferrum_kernel::{Ctx, Doc, DocHook, Error, FieldError, HookCtx, Kernel, Result, Tx};
use serde_json::{Value, json};
use std::collections::HashSet;
use uuid::Uuid;

/// Statuses that reserve the technicians' time, least advanced first.
pub const ACTIVE: [&str; 4] = ["Scheduled", "Dispatched", "En Route", "On Site"];

/// An appointment is at most this long (a multi-day installation is one appointment).
const MAX_DAYS: i64 = 31;

/// One visit of a work order with its technicians `(technician, name, user email)`.
#[derive(Debug, Clone)]
pub struct Visit {
    pub id: Uuid,
    pub status: String,
    pub start: Ts,
    pub end: Ts,
    pub technicians: Vec<(Uuid, Option<String>, Option<String>)>,
}

pub async fn of_work_order(tx: &mut Tx, ctx: &Ctx, wo: Uuid, exclude: Option<Uuid>) -> Result<Vec<Visit>> {
    let table = child_table(ctx, "ServiceAppointment", "technicians")?;
    let found: Vec<(Uuid, String, Ts, Ts, Option<Uuid>, Option<String>, Option<String>)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select a.id, a.status, a.scheduled_start, a.scheduled_end, t.technician, t.technician_name, t.user_email \
         from e_service_appointment a left join {table} t on t.tenant_id = a.tenant_id and t.parent_id = a.id \
         where a.tenant_id = $1 and a.work_order = $2 and ($3::uuid is null or a.id <> $3) order by a.scheduled_start, a.id, t.idx"
    )))
    .bind(ctx.tenant)
    .bind(wo)
    .bind(exclude)
    .fetch_all(&mut **tx)
    .await?;
    let mut out: Vec<Visit> = Vec::new();
    for (aid, status, start, end, tech, name, email) in found {
        if out.last().is_none_or(|v| v.id != aid) {
            out.push(Visit { id: aid, status, start, end, technicians: vec![] });
        }
        if let (Some(v), Some(t)) = (out.last_mut(), tech) {
            v.technicians.push((t, name, email));
        }
    }
    Ok(out)
}

fn technician_ids(doc: &Doc) -> Vec<Option<Uuid>> {
    rows(doc, "technicians").iter().map(|r| id(r, "technician")).collect()
}

fn resource_ids(doc: &Doc) -> Vec<Option<Uuid>> {
    rows(doc, "resources").iter().map(|r| id(r, "resource")).collect()
}

/// `Mon 2 Nov 10:00–12:00` in the workspace's time zone.
pub fn window(ctx: &Ctx, start: Ts, end: Ts) -> String {
    let tz = crate::logic::zone(None, &ctx.schema.timezone);
    let (a, z) = (start.with_timezone(&tz), end.with_timezone(&tz));
    if a.date_naive() == z.date_naive() {
        format!("{} {}–{}", a.format("%a %-d %b"), a.format("%H:%M"), z.format("%H:%M"))
    } else {
        format!("{} {} – {} {}", a.format("%a %-d %b"), a.format("%H:%M"), z.format("%a %-d %b"), z.format("%H:%M"))
    }
}

/// Sets an appointment's status (and timestamps) and releases or keeps its technicians' time.
pub async fn set_status(k: &Kernel, ctx: &Ctx, tx: &mut Tx, appointment: Uuid, status: &str, extra: Doc) -> Result<()> {
    let mut values = extra;
    values.insert("status".into(), json!(status));
    k.set_values_tx(&sys(ctx), tx, "ServiceAppointment", appointment, values).await?;
    for field in ["technicians", "resources"] {
        let table = child_table(ctx, "ServiceAppointment", field)?;
        sqlx::query(sqlx::AssertSqlSafe(format!("update {table} set busy = $3, updated_at = now() where tenant_id = $1 and parent_id = $2 and busy <> $3")))
            .bind(ctx.tenant)
            .bind(appointment)
            .bind(ACTIVE.contains(&status))
            .execute(&mut **tx)
            .await?;
    }
    // A visit that will not happen any more: its customer's link (Maps) opens nothing.
    if !ACTIVE.contains(&status) {
        crate::maps::ended(k, ctx, tx, appointment).await;
    }
    Ok(())
}

/// Queues everything that books or blocks one technician's time (visits and time off) until the
/// end of the transaction, so whichever is written second sees the first.
pub(crate) async fn lock_technician(tx: &mut Tx, tenant: Uuid, technician: Uuid) -> Result<()> {
    sqlx::query("select pg_advisory_xact_lock(hashtextextended('ferrum:field_service:technician:' || $1::text || ':' || $2::text, 0))")
        .bind(tenant)
        .bind(technician)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Queues bookings of the same technicians (sorted, so two bookings never wait on each other),
/// then names the active appointments and the time off in the way. The exclusion constraint stays
/// the guarantee against double booking; the shared lock is the one against booking into time off.
async fn check_free(hc: &mut HookCtx<'_>, doc: &Doc, start: Ts, end: Ts) -> Result<Vec<FieldError>> {
    let mut techs: Vec<Uuid> = rows(doc, "technicians").iter().filter_map(|r| id(r, "technician")).collect();
    techs.sort();
    techs.dedup();
    for t in &techs {
        lock_technician(hc.tx, hc.ctx.tenant, *t).await?;
    }
    // Then the resources, sorted: every path locks technicians before resources, so none waits on another.
    let mut kept: Vec<Uuid> = rows(doc, "resources").iter().filter_map(|r| id(r, "resource")).collect();
    kept.sort();
    kept.dedup();
    for r in &kept {
        sqlx::query("select pg_advisory_xact_lock(hashtextextended('ferrum:field_service:resource:' || $1::text || ':' || $2::text, 0))")
            .bind(hc.ctx.tenant)
            .bind(r)
            .execute(&mut **hc.tx)
            .await?;
    }
    let held = child_table(hc.ctx, "ServiceAppointment", "resources")?;
    let taken: Vec<(Uuid, String, String, Ts, Ts)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select t.resource, coalesce(t.resource_name, ''), coalesce(a.number, a.id::text), t.slot_start, t.slot_end from {held} t \
         join e_service_appointment a on a.tenant_id = t.tenant_id and a.id = t.parent_id \
         where t.tenant_id = $1 and t.busy and t.resource = any($2) and t.parent_id <> $3 \
         and tstzrange(t.slot_start, t.slot_end, '[)') && tstzrange($4, $5, '[)') order by t.slot_start"
    )))
    .bind(hc.ctx.tenant)
    .bind(&kept)
    .bind(id(doc, "id"))
    .bind(start)
    .bind(end)
    .fetch_all(&mut **hc.tx)
    .await?;
    let table = child_table(hc.ctx, "ServiceAppointment", "technicians")?;
    let clashes: Vec<(Uuid, String, Ts, Ts)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select t.technician, coalesce(a.number, a.id::text), t.slot_start, t.slot_end from {table} t \
         join e_service_appointment a on a.tenant_id = t.tenant_id and a.id = t.parent_id \
         where t.tenant_id = $1 and t.busy and t.technician = any($2) and t.parent_id <> $3 \
         and tstzrange(t.slot_start, t.slot_end, '[)') && tstzrange($4, $5, '[)') order by t.slot_start"
    )))
    .bind(hc.ctx.tenant)
    .bind(&techs)
    .bind(id(doc, "id"))
    .bind(start)
    .bind(end)
    .fetch_all(&mut **hc.tx)
    .await?;
    let off: Vec<(Uuid, String, Ts, Ts)> = sqlx::query_as(
        "select technician, reason, from_time, to_time from e_technician_time_off \
         where tenant_id = $1 and technician = any($2) and from_time < $4 and to_time > $3 order by from_time",
    )
    .bind(hc.ctx.tenant)
    .bind(&techs)
    .bind(start)
    .bind(end)
    .fetch_all(&mut **hc.tx)
    .await?;
    let mut errors = Vec::new();
    for (i, r) in rows(doc, "technicians").iter().enumerate() {
        let who = s(r, "technician_name").unwrap_or("the technician");
        if let Some((_, number, a, z)) = clashes.iter().find(|c| Some(c.0) == id(r, "technician")) {
            errors.push(FieldError::new("technician", format!("{who} is already booked {} on {number}", window(hc.ctx, *a, *z))).in_row("technicians", i));
        }
        if let Some((_, reason, a, z)) = off.iter().find(|o| Some(o.0) == id(r, "technician")) {
            errors.push(FieldError::new("technician", format!("{who} is off ({reason}) {}", window(hc.ctx, *a, *z))).in_row("technicians", i));
        }
    }
    for (i, r) in rows(doc, "resources").iter().enumerate() {
        if let Some((_, name, number, a, z)) = taken.iter().find(|c| Some(c.0) == id(r, "resource")) {
            errors.push(FieldError::new("resource", format!("{name} is already booked {} on {number}", window(hc.ctx, *a, *z))).in_row("resources", i));
        }
    }
    Ok(errors)
}

pub struct AppointmentHook;

#[async_trait]
impl DocHook for AppointmentHook {
    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        let old = stored(hc, doc).await?;
        if let Some(o) = &old {
            // A moved visit is reminded again.
            if o.get("scheduled_start") != doc.get("scheduled_start") {
                doc.insert("reminder_sent_at".into(), Value::Null);
            }
            if o.get("work_order") != doc.get("work_order") {
                return Err(Error::field("work_order", "cannot change; cancel this appointment and schedule the other work order"));
            }
            let moved = ["scheduled_start", "scheduled_end"].iter().any(|f| o.get(*f) != doc.get(*f))
                || technician_ids(o) != technician_ids(doc)
                || resource_ids(o) != resource_ids(doc);
            match (moved, s(o, "status").unwrap_or("Scheduled")) {
                (false, _) | (true, "Scheduled") => {}
                // Changed after dispatch: it has to be dispatched again.
                (true, "Dispatched") => set(doc, "status", "Scheduled"),
                (true, other) => {
                    return Err(Error::invalid(format!(
                        "an appointment that is {} cannot be moved; schedule a new visit from the work order",
                        other.to_lowercase()
                    )));
                }
            }
        }
        let busy = ACTIVE.contains(&s(doc, "status").unwrap_or("Scheduled"));
        let (start, end) = (doc.get("scheduled_start").cloned().unwrap_or(Value::Null), doc.get("scheduled_end").cloned().unwrap_or(Value::Null));
        // Every row reserves its technician's or resource's time while the appointment is active.
        for table in ["technicians", "resources"] {
            let stamped: Vec<Value> = rows(doc, table)
                .into_iter()
                .map(|mut r| {
                    r.insert("slot_start".into(), start.clone());
                    r.insert("slot_end".into(), end.clone());
                    r.insert("busy".into(), json!(busy));
                    Value::Object(r)
                })
                .collect();
            set(doc, table, Value::Array(stamped));
        }
        Ok(())
    }

    async fn validate(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let old = stored(hc, doc).await?;
        let (Some(start), Some(end)) = (ts(doc, "scheduled_start"), ts(doc, "scheduled_end")) else { return Ok(()) };
        let mut errors = Vec::new();
        if end <= start {
            return Err(Error::field("scheduled_end", "must be after the start"));
        }
        if end - start > Duration::days(MAX_DAYS) {
            errors.push(FieldError::new("scheduled_end", format!("an appointment lasts at most {MAX_DAYS} days")));
        }
        // The work order first, then the technicians: the order the work order's actions lock in.
        let wo = match id(doc, "work_order") {
            Some(w) => Some(hc.kernel.get_tx(&sys(hc.ctx), hc.tx, "ServiceWorkOrder", w, true).await?),
            None => None,
        };
        if old.is_none()
            && let Some(w) = &wo
            && (crate::int(w, "docstatus") != 0 || !s(w, "status").is_some_and(|st| OPEN.contains(&st)))
        {
            errors.push(FieldError::new(
                "work_order",
                format!("is {}; only open work orders get appointments", s(w, "status").unwrap_or_default().to_lowercase()),
            ));
        }
        let known: HashSet<Option<Uuid>> = old.as_ref().map(|o| technician_ids(o).into_iter().collect()).unwrap_or_default();
        let mut seen = HashSet::new();
        for (i, r) in rows(doc, "technicians").iter().enumerate() {
            let Some(t) = id(r, "technician") else { continue };
            if !seen.insert(t) {
                errors.push(FieldError::new("technician", "is listed twice").in_row("technicians", i));
            } else if !known.contains(&Some(t))
                && let Some(tech) = linked(hc.kernel, hc.ctx, hc.tx, "Technician", t).await?
                && !ferrum_domain::util::b(&tech, "active")
            {
                errors.push(FieldError::new("technician", "is inactive").in_row("technicians", i));
            }
        }
        let known: HashSet<Option<Uuid>> = old.as_ref().map(|o| resource_ids(o).into_iter().collect()).unwrap_or_default();
        let mut seen = HashSet::new();
        for (i, r) in rows(doc, "resources").iter().enumerate() {
            let Some(res) = id(r, "resource") else { continue };
            if !seen.insert(res) {
                errors.push(FieldError::new("resource", "is listed twice").in_row("resources", i));
            } else if !known.contains(&Some(res))
                && let Some(found) = linked(hc.kernel, hc.ctx, hc.tx, "ServiceResource", res).await?
                && !ferrum_domain::util::b(&found, "active")
            {
                errors.push(FieldError::new("resource", "is inactive").in_row("resources", i));
            }
        }
        if !errors.is_empty() {
            return Err(Error::Validation(errors));
        }
        if ACTIVE.contains(&s(doc, "status").unwrap_or("Scheduled")) {
            let clashes = check_free(hc, doc, start, end).await?;
            if !clashes.is_empty() {
                return Err(Error::Validation(clashes));
            }
        }
        Ok(())
    }

    async fn after_save(&self, hc: &mut HookCtx<'_>, doc: &Doc, _old: Option<&Doc>) -> Result<()> {
        match id(doc, "work_order") {
            Some(wo) => work_order::refresh(hc.kernel, hc.ctx, hc.tx, wo, None).await,
            None => Ok(()),
        }
    }

    async fn before_delete(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if !matches!(s(doc, "status"), Some("Scheduled" | "Cancelled")) {
            return Err(Error::invalid("only appointments not yet dispatched (or cancelled ones) can be deleted; cancel it instead"));
        }
        match (id(doc, "work_order"), id(doc, "id")) {
            (Some(wo), Some(me)) => work_order::refresh(hc.kernel, hc.ctx, hc.tx, wo, Some(me)).await,
            _ => Ok(()),
        }
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, _params: &Value) -> Result<Option<Value>> {
        if name != "cancel_appointment" {
            return Ok(None);
        }
        require_dispatcher(hc.ctx, "cancel appointments")?;
        let appt = id(doc, "id").ok_or_else(|| Error::internal("appointment without id"))?;
        let was = s(doc, "status").unwrap_or_default().to_string();
        set_status(hc.kernel, hc.ctx, hc.tx, appt, "Cancelled", Doc::new()).await?;
        if let Some(wo) = id(doc, "work_order") {
            work_order::refresh(hc.kernel, hc.ctx, hc.tx, wo, None).await?;
            if was != "Scheduled" {
                let w = get(hc.kernel, hc.ctx, hc.tx, "ServiceWorkOrder", wo).await?;
                let title = format!("Visit for {} on {} was cancelled", label(&w), window_of(hc.ctx, doc));
                notify::emails(hc.tx, hc.ctx.tenant, &emails(doc), &title, "ServiceWorkOrder", wo).await?;
            }
        }
        Ok(Some(json!({"status": "Cancelled"})))
    }
}

fn emails(doc: &Doc) -> Vec<String> {
    rows(doc, "technicians").iter().filter_map(|r| s(r, "user_email").map(str::to_string)).collect()
}

fn window_of(ctx: &Ctx, doc: &Doc) -> String {
    match (ts(doc, "scheduled_start"), ts(doc, "scheduled_end")) {
        (Some(a), Some(z)) => window(ctx, a, z),
        _ => String::new(),
    }
}

pub(crate) fn param_ts(params: &Value, key: &str) -> Result<Option<Ts>> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(v)) => ferrum_kernel::value::parse_datetime(v).map(Some).map_err(|m| Error::field(key, m)),
        Some(_) => Err(Error::field(key, "must be a date-time (RFC 3339)")),
    }
}

/// `schedule` on a work order: `{technicians: [id] | technician: id, start, end? | duration_minutes?,
/// notes?}`. Moves the current appointment while it is only scheduled or dispatched; when a
/// technician is already on the way or on site, that visit ends (Cannot Complete) and a new one is
/// planned (a revisit); otherwise a new appointment is made.
pub async fn schedule(hc: &mut HookCtx<'_>, wo: &Doc, params: &Value) -> Result<Value> {
    require_dispatcher(hc.ctx, "schedule work orders")?;
    let wo_id = id(wo, "id").ok_or_else(|| Error::internal("work order without id"))?;
    let status = s(wo, "status").unwrap_or("New");
    if !OPEN.contains(&status) {
        return Err(Error::invalid(format!("a work order that is {} cannot be scheduled", status.to_lowercase())));
    }
    let technicians: Vec<Uuid> = match (params.get("technicians"), params.get("technician")) {
        (Some(Value::Array(list)), _) => list
            .iter()
            .map(|v| v.as_str().and_then(|x| x.parse().ok()).ok_or_else(|| Error::field("technicians", "must be a list of technician ids")))
            .collect::<Result<_>>()?,
        // Through the gate, ids separated by commas (an action parameter has no list type).
        (Some(Value::String(text)), _) => text
            .split(',')
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .map(|x| x.parse().map_err(|_| Error::field("technicians", "must be technician ids separated by commas")))
            .collect::<Result<_>>()?,
        (_, Some(Value::String(t))) => vec![t.parse().map_err(|_| Error::field("technician", "is not a technician id"))?],
        _ => vec![],
    };
    if technicians.is_empty() || technicians.len() > 20 {
        return Err(Error::field("technicians", "choose one to 20 technicians"));
    }
    let start = param_ts(params, "start")?.ok_or_else(|| Error::field("start", "is required (RFC 3339 date-time)"))?;
    let end = match param_ts(params, "end")? {
        Some(e) => e,
        None => {
            let settings = Settings::load(hc.kernel, hc.ctx, hc.tx).await?;
            let minutes = match params.get("duration_minutes") {
                Some(v) if !v.is_null() => {
                    v.as_i64().filter(|m| (1..=MAX_DAYS * 1440).contains(m)).ok_or_else(|| Error::field("duration_minutes", "must be a number of minutes"))?
                }
                _ => Some(crate::int(wo, "estimated_duration_minutes")).filter(|m| *m > 0).unwrap_or(settings.default_duration),
            };
            start + Duration::minutes(minutes)
        }
    };
    let notes = params.get("notes").and_then(Value::as_str).map(str::to_string);
    // Absent: a moved visit keeps its resources. Given (even empty): they replace them.
    let resources: Option<Vec<Uuid>> = match params.get("resources") {
        None | Some(Value::Null) => None,
        Some(Value::Array(list)) => Some(
            list.iter()
                .map(|v| v.as_str().and_then(|x| x.parse().ok()).ok_or_else(|| Error::field("resources", "must be a list of resource ids")))
                .collect::<Result<_>>()?,
        ),
        Some(Value::String(text)) => Some(
            text.split(',')
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(|x| x.parse().map_err(|_| Error::field("resources", "must be resource ids separated by commas")))
                .collect::<Result<_>>()?,
        ),
        Some(_) => return Err(Error::field("resources", "must be resource ids")),
    };
    if resources.as_ref().is_some_and(|r| r.len() > 20) {
        return Err(Error::field("resources", "at most 20 resources"));
    }
    let resource_rows = |existing: Option<&Doc>, list: &[Uuid]| -> Value {
        Value::Array(
            list.iter()
                .map(|r| {
                    let keep = existing.and_then(|e| rows(e, "resources").into_iter().find(|x| id(x, "resource") == Some(*r)));
                    match keep.and_then(|x| x.get("id").cloned()) {
                        Some(rid) => json!({"id": rid, "resource": r.to_string()}),
                        None => json!({"resource": r.to_string()}),
                    }
                })
                .collect(),
        )
    };
    let current = match id(wo, "current_appointment") {
        Some(a) => linked(hc.kernel, hc.ctx, hc.tx, "ServiceAppointment", a).await?,
        None => None,
    };
    let row_for = |existing: Option<&Doc>, t: &Uuid| {
        let keep = existing.and_then(|e| rows(e, "technicians").into_iter().find(|r| id(r, "technician") == Some(*t)));
        match keep.and_then(|r| r.get("id").cloned()) {
            Some(rid) => json!({"id": rid, "technician": t.to_string()}),
            None => json!({"technician": t.to_string()}),
        }
    };
    let mut fields = Doc::new();
    fields.insert("scheduled_start".into(), ts_value(start));
    fields.insert("scheduled_end".into(), ts_value(end));
    if let Some(n) = &notes {
        fields.insert("notes".into(), json!(n));
    }
    let movable = current.as_ref().filter(|c| matches!(s(c, "status"), Some("Scheduled" | "Dispatched")));
    let appointment = match movable {
        Some(c) => {
            let cid = id(c, "id").ok_or_else(|| Error::internal("appointment without id"))?;
            fields.insert("technicians".into(), Value::Array(technicians.iter().map(|t| row_for(Some(c), t)).collect()));
            if let Some(list) = &resources {
                fields.insert("resources".into(), resource_rows(Some(c), list));
            }
            hc.kernel.update_tx(hc.ctx, hc.tx, "ServiceAppointment", cid, fields, None).await?
        }
        None => {
            if let Some(c) = current.as_ref().filter(|c| matches!(s(c, "status"), Some("En Route" | "On Site"))) {
                // The job is not finished on this visit: it ends now and another one is planned.
                let mut ended = Doc::new();
                ended.insert("actual_end".into(), ts_value(Utc::now()));
                set_status(hc.kernel, hc.ctx, hc.tx, id(c, "id").unwrap_or_default(), "Cannot Complete", ended).await?;
            }
            fields.insert("work_order".into(), json!(wo_id.to_string()));
            fields.insert("technicians".into(), Value::Array(technicians.iter().map(|t| row_for(None, t)).collect()));
            fields.insert("resources".into(), resource_rows(None, resources.as_deref().unwrap_or_default()));
            hc.kernel.insert_tx(hc.ctx, hc.tx, "ServiceAppointment", fields).await?
        }
    };
    let now = get(hc.kernel, hc.ctx, hc.tx, "ServiceWorkOrder", wo_id).await?;
    let mut out = created("ServiceAppointment", &appointment);
    out["scheduled_start"] = appointment.get("scheduled_start").cloned().unwrap_or(Value::Null);
    out["scheduled_end"] = appointment.get("scheduled_end").cloned().unwrap_or(Value::Null);
    out["appointment_status"] = appointment.get("status").cloned().unwrap_or(Value::Null);
    out["status"] = now.get("status").cloned().unwrap_or(Value::Null);
    out["resources"] = Value::Array(rows(&appointment, "resources").iter().filter_map(|r| r.get("resource").cloned()).collect());
    Ok(out)
}

/// The crew of a work order, or a dispatcher, may move it along.
pub(crate) fn require_crew_or_dispatcher(ctx: &Ctx, wo: &Doc) -> Result<()> {
    let me = ctx.email.to_lowercase();
    if is_dispatcher(ctx) || rows(wo, "crew").iter().any(|r| s(r, "user_email") == Some(me.as_str())) {
        Ok(())
    } else {
        Err(Error::Forbidden("you are not assigned to this work order".into()))
    }
}

/// `dispatch` (Scheduled → Dispatched; dispatchers), `start_travel` (→ En Route) and `arrive`
/// (→ On Site; the crew or a dispatcher). The current appointment moves and the work order
/// follows; the first arrival meets (or misses) the response target. Setting off and arriving
/// held on a phone without a connection carry when they were taken (`at`).
pub async fn advance(hc: &mut HookCtx<'_>, wo: &Doc, to: &str, params: &Value) -> Result<Value> {
    if to == "Dispatched" {
        require_dispatcher(hc.ctx, "dispatch work orders")?;
    } else {
        require_crew_or_dispatcher(hc.ctx, wo)?;
    }
    let wo_id = id(wo, "id").ok_or_else(|| Error::internal("work order without id"))?;
    let appt_id = id(wo, "current_appointment").ok_or_else(|| Error::invalid("schedule the work order first"))?;
    let appt = hc.kernel.get_tx(&sys(hc.ctx), hc.tx, "ServiceAppointment", appt_id, true).await?;
    let from = s(&appt, "status").unwrap_or_default().to_string();
    let allowed = matches!((from.as_str(), to), ("Scheduled", "Dispatched") | ("Dispatched", "En Route") | ("Dispatched" | "En Route", "On Site"));
    if !allowed {
        return Err(Error::invalid(format!("the appointment is {}; it cannot become {}", from.to_lowercase(), to.to_lowercase())));
    }
    // Not on site before setting off, nor before the job was reported.
    let floor = if to == "On Site" { [ts(&appt, "travel_started_at"), ts(wo, "reported_at")].into_iter().flatten().max() } else { None };
    let held = if to == "Dispatched" { None } else { held_at(params, floor)? };
    let now = held.unwrap_or_else(Utc::now);
    let mut stamps = Doc::new();
    let mut wo_stamps = Doc::new();
    match to {
        "En Route" => {
            stamps.insert("travel_started_at".into(), ts_value(now));
            if s(wo, "travel_started_at").is_none() {
                wo_stamps.insert("travel_started_at".into(), ts_value(now));
            }
        }
        "On Site" => {
            stamps.insert("actual_start".into(), ts_value(now));
            if s(wo, "arrived_at").is_none() {
                wo_stamps.insert("arrived_at".into(), ts_value(now));
            }
        }
        _ => {}
    }
    set_status(hc.kernel, hc.ctx, hc.tx, appt_id, to, stamps).await?;
    if !wo_stamps.is_empty() {
        hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, "ServiceWorkOrder", wo_id, wo_stamps).await?;
    }
    // Arriving ends a hold, at the moment of arrival.
    if to == "On Site" {
        work_order::end_hold(hc.kernel, hc.ctx, hc.tx, wo, now).await?;
    }
    work_order::refresh(hc.kernel, hc.ctx, hc.tx, wo_id, None).await?;
    let fresh = get(hc.kernel, hc.ctx, hc.tx, "ServiceWorkOrder", wo_id).await?;
    let when = window_of(hc.ctx, &appt);
    let mut emailed = false;
    match to {
        "Dispatched" => {
            let title = format!("{} dispatched to you: {when}", label(&fresh));
            notify::emails(hc.tx, hc.ctx.tenant, &emails(&appt), &title, "ServiceWorkOrder", wo_id).await?;
            let values = json!({"when": when, "technicians": crew_names(&appt)});
            emailed = tell_customer(hc.kernel, hc.ctx, hc.tx, &fresh, "field_service.visit_scheduled", values).await?;
        }
        // Not "on the way now" for setting off a phone sent long after.
        "En Route" if held.is_none_or(|t| t > Utc::now() - Duration::minutes(5)) => {
            let who = rows(&appt, "technicians").iter().find_map(|r| s(r, "technician_name").map(first_name)).unwrap_or_else(|| "Your technician".into());
            // With Maps and a technician who shares their position, the customer is given a link to follow them.
            let follow = crate::maps::share_for(hc.kernel, hc.ctx, hc.tx, &appt, &fresh).await;
            let values = json!({"technician": who, "follow_link": follow.unwrap_or_default()});
            emailed = tell_customer(hc.kernel, hc.ctx, hc.tx, &fresh, "field_service.on_the_way", values).await?;
        }
        "On Site" => crate::maps::arrived(hc.kernel, hc.ctx, hc.tx, appt_id).await,
        _ => {}
    }
    Ok(json!({"status": fresh.get("status"), "appointment": appt_id.to_string(), "customer_emailed": emailed}))
}

/// Customers see technicians by first name only.
pub fn first_name(full: &str) -> String {
    full.split_whitespace().next().unwrap_or_default().to_string()
}

/// The crew of a visit as its customer sees them: first names joined with "and", or "our technician".
fn crew_names(appt: &Doc) -> String {
    let first: Vec<String> = rows(appt, "technicians").iter().filter_map(|r| s(r, "technician_name").map(first_name)).collect();
    if first.is_empty() { "our technician".into() } else { first.join(" and ") }
}

/// Tells the work order's customer with the package's template `template` when the settings say so: by e-mail to the work
/// order's contact (or its request's, or the customer's), and by text to the number given for this job (the work order's or
/// its request's; never the customer master's). `values` gets the request's tracking link (empty without a request).
pub(crate) async fn tell_customer(k: &Kernel, ctx: &Ctx, tx: &mut Tx, wo: &Doc, template: &str, mut values: Value) -> Result<bool> {
    let settings = Settings::load(k, ctx, tx).await?;
    if !settings.notify_customer {
        return Ok(false);
    }
    let request = match id(wo, "service_request") {
        Some(r) => linked(k, ctx, tx, "ServiceRequest", r).await?,
        None => None,
    };
    let customer = match id(wo, "customer") {
        Some(c) => linked(k, ctx, tx, "Customer", c).await?,
        None => None,
    };
    let email = s(wo, "contact_email")
        .or_else(|| request.as_ref().and_then(|r| s(r, "contact_email")))
        .or_else(|| customer.as_ref().and_then(|c| s(c, "email")))
        .map(str::to_string);
    let phone = s(wo, "contact_phone").or_else(|| request.as_ref().and_then(|r| s(r, "contact_phone"))).map(str::to_string);
    let to = notify::Reach { email, phone };
    if to.email.is_none() && to.phone.is_none() {
        return Ok(false);
    }
    let link = match request.as_ref().and_then(|r| id(r, "id")) {
        Some(r) => {
            let (path, url, _) = crate::request::tracking_link(k, ctx, tx, r, settings.tracking_days).await?;
            url.unwrap_or(path)
        }
        None => String::new(),
    };
    if let Some(v) = values.as_object_mut() {
        v.insert("tracking_link".into(), json!(link));
    }
    let wo_id = id(wo, "id").ok_or_else(|| Error::internal("work order without id"))?;
    notify::customer(k, ctx, tx, template, "ServiceWorkOrder", wo_id, &to, values).await
}

/// Reminds the customers of visits starting within the settings' `reminder_hours`, once per visit (a moved visit is
/// reminded again: `before_validate` clears `reminder_sent_at`). Each visit in a transaction of its own, under its row
/// lock; one that cannot be reached is marked too, so it is not tried every minute. Returns how many were taken.
pub async fn remind_due(k: &Kernel, ctx: &Ctx) -> Result<usize> {
    let due: Vec<Uuid> = {
        let mut tx = k.db.tenant_tx(ctx.tenant).await?;
        let settings = Settings::load(k, ctx, &mut tx).await?;
        if !settings.notify_customer || settings.reminder_hours == 0 {
            return Ok(0);
        }
        let due = sqlx::query_scalar(
            "select id from e_service_appointment where tenant_id = $1 and status in ('Scheduled', 'Dispatched') and reminder_sent_at is null \
             and scheduled_start > now() and scheduled_start <= now() + make_interval(hours => $2::int) order by scheduled_start, id limit 200",
        )
        .bind(ctx.tenant)
        .bind(settings.reminder_hours as i32)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        due
    };
    let mut taken = 0;
    for appt in due {
        match remind_one(k, ctx, appt).await {
            Ok(true) => taken += 1,
            Ok(false) => {}
            Err(e) => tracing::warn!(tenant = %ctx.tenant, appointment = %appt, "visit reminder failed: {e}"),
        }
    }
    Ok(taken)
}

async fn remind_one(k: &Kernel, ctx: &Ctx, appt_id: Uuid) -> Result<bool> {
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let settings = Settings::load(k, ctx, &mut tx).await?;
    let appt = k.get_tx(ctx, &mut tx, "ServiceAppointment", appt_id, true).await?;
    let now = Utc::now();
    // Checked again under the lock: another run, a move or a dispatch may have come first.
    let due = matches!(s(&appt, "status"), Some("Scheduled" | "Dispatched"))
        && s(&appt, "reminder_sent_at").is_none()
        && ts(&appt, "scheduled_start").is_some_and(|st| st > now && st <= now + Duration::hours(settings.reminder_hours));
    if !due {
        return Ok(false);
    }
    if let Some(w) = id(&appt, "work_order") {
        let wo = get(k, ctx, &mut tx, "ServiceWorkOrder", w).await?;
        let values = json!({"when": window_of(ctx, &appt), "technicians": crew_names(&appt)});
        tell_customer(k, ctx, &mut tx, &wo, "field_service.visit_reminder", values).await?;
    }
    let mut stamp = Doc::new();
    stamp.insert("reminder_sent_at".into(), ts_value(now));
    k.set_values_tx(&sys(ctx), &mut tx, "ServiceAppointment", appt_id, stamp).await?;
    tx.commit().await?;
    Ok(true)
}

/// On completion the visit on site ends now; other visits still planned are no longer needed.
pub async fn close_for_completion(k: &Kernel, ctx: &Ctx, tx: &mut Tx, wo: Uuid) -> Result<()> {
    let now = Utc::now();
    for v in of_work_order(tx, ctx, wo, None).await? {
        match v.status.as_str() {
            "On Site" => {
                let mut ended = Doc::new();
                ended.insert("actual_end".into(), ts_value(now));
                set_status(k, ctx, tx, v.id, "Completed", ended).await?;
            }
            st if ACTIVE.contains(&st) => set_status(k, ctx, tx, v.id, "Cancelled", Doc::new()).await?,
            _ => {}
        }
    }
    Ok(())
}

/// Cancels a work order's active appointments; returns the emails of technicians who had been
/// dispatched (they are told).
pub async fn cancel_open(k: &Kernel, ctx: &Ctx, tx: &mut Tx, wo: Uuid) -> Result<Vec<String>> {
    let mut told = Vec::new();
    for v in of_work_order(tx, ctx, wo, None).await? {
        if !ACTIVE.contains(&v.status.as_str()) {
            continue;
        }
        if v.status != "Scheduled" {
            told.extend(v.technicians.iter().filter_map(|t| t.2.clone()));
        }
        set_status(k, ctx, tx, v.id, "Cancelled", Doc::new()).await?;
    }
    Ok(told)
}
