//! Service work orders. Every save derives the site and coverage (equipment, warranty, contract),
//! the checklist from its template, labour hours and rates, totals and the SLA verdict.
//! Completing is submitting: required checklist items, the signature and stock are checked, the
//! parts leave stock on a Material Issue and the work order is frozen. [`refresh`] re-derives the
//! crew, schedule, status and SLA after anything else changes (appointments, arrival, time).

use crate::logic::{self, Ts};
use crate::setup::{Settings, coordinates, has, point};
use crate::{appointment, dispatch, held_at, int, invoice, linked, my_technician, notify, opt_ts, require_dispatcher, stored, ts, ts_value};
use async_trait::async_trait;
use chrono::{Duration, Utc};
use ferrum_domain::util::{Company, b, company, d, elevated, get, id, money, round, rows, s, set, sys};
use ferrum_kernel::value::parse_date;
use ferrum_kernel::{Action, Calendar, Ctx, Doc, DocHook, Error, FieldError, HookCtx, Kernel, Result, Tx, outbox};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use uuid::Uuid;

/// Statuses of a work order that is still being worked on (a draft that is not cancelled).
pub const OPEN: [&str; 5] = ["New", "Scheduled", "Dispatched", "En Route", "On Site"];

pub struct WorkOrderHook;

/// `number customer` for messages.
pub fn label(doc: &Doc) -> String {
    format!("{} {}", s(doc, "number").unwrap_or("Work order"), s(doc, "customer_name").unwrap_or_default()).trim().to_string()
}

fn row_by_id(old: Option<&Doc>, table: &str, row: &Doc) -> Option<Doc> {
    let rid = s(row, "id")?;
    old.and_then(|o| rows(o, table).into_iter().find(|r| s(r, "id") == Some(rid)))
}

/// A child row made by the engine (rows from users get their ids from the kernel).
fn new_row(mut row: Doc, idx: usize) -> Value {
    row.insert("id".into(), json!(Uuid::now_v7().to_string()));
    row.insert("idx".into(), json!(idx));
    Value::Object(row)
}

fn delta(doc: &Doc, fields: Doc) -> Doc {
    fields.into_iter().filter(|(k, v)| doc.get(k).unwrap_or(&Value::Null) != v).collect()
}

/// The workspace-local date of an instant.
fn local_day(ctx: &Ctx, t: Ts) -> chrono::NaiveDate {
    t.with_timezone(&logic::zone(None, &ctx.schema.timezone)).date_naive()
}

// ───────────────────────────── service levels and coverage ─────────────────────────────

/// The spans a work order was on hold, up to `until` (an open hold runs to it).
fn stops(doc: &Doc, until: Ts) -> Vec<(Ts, Ts)> {
    rows(doc, "holds")
        .iter()
        .filter_map(|h| {
            let from = ts(h, "from_time")?.min(until);
            Some((from, ts(h, "to_time").unwrap_or(until).min(until).max(from)))
        })
        .filter(|(a, z)| z > a)
        .collect()
}

/// The name of the calendar a work order's deadlines count on: its contract's, else the settings'.
fn calendar_name(settings: &Settings, contract: Option<&Doc>) -> Option<String> {
    contract.and_then(|c| s(c, "sla_calendar")).map(str::trim).filter(|n| !n.is_empty()).map(str::to_string).or_else(|| settings.sla_calendar.clone())
}

/// The calendar a work order's deadlines count on, when one is named and still exists.
pub async fn calendar_of(tx: &mut Tx, tenant: Uuid, settings: &Settings, contract: Option<&Doc>) -> Result<Option<Calendar>> {
    match calendar_name(settings, contract) {
        Some(name) => ferrum_kernel::load_calendar(tx, tenant, &name).await,
        None => Ok(None),
    }
}

/// The SLA fields of a work order as of `now`. The clock starts when the problem was reported (a
/// planned contract visit: at the start of its due day); targets come from the contract when it
/// sets them, else from the priority's targets in the settings, and count on `cal`'s open hours
/// when a calendar is named, without the time the work order was on hold. On hold and not yet
/// breached it is Paused. Cancelling stops the clock.
pub fn sla_fields(settings: &Settings, contract: Option<&Doc>, doc: &Doc, timezone: &str, now: Ts, cal: Option<&Calendar>) -> Doc {
    let start = match s(doc, "contract_due_date").and_then(|v| parse_date(v).ok()) {
        Some(day) => Some(logic::local_instant(logic::zone(None, timezone), day, 0)),
        None => ts(doc, "reported_at"),
    };
    let priority = s(doc, "priority").unwrap_or("Medium");
    let target = |field: &str, pick: fn(&(Decimal, Decimal)) -> Decimal| {
        contract.map(|c| d(c, field)).filter(|h| *h > Decimal::ZERO).or_else(|| settings.sla.get(priority).map(pick))
    };
    let mut out = Doc::new();
    match (start, target("sla_response_hours", |t| t.0), target("sla_resolution_hours", |t| t.1)) {
        (Some(start), Some(r), Some(z)) => {
            let stop = ts(doc, "cancelled_at").unwrap_or(now);
            let held = stops(doc, stop);
            let (response_due, resolution_due) = (logic::due(cal, start, r, &held), logic::due(cal, start, z, &held));
            let mut v = logic::sla_verdict(start, response_due, resolution_due, ts(doc, "arrived_at"), ts(doc, "completed_at"), stop);
            if b(doc, "on_hold") && v.status != "Breached" {
                v.status = "Paused";
            }
            out.insert("sla_start".into(), ts_value(start));
            out.insert("response_hours".into(), money(r));
            out.insert("resolution_hours".into(), money(z));
            out.insert("response_due".into(), ts_value(v.response_due));
            out.insert("resolution_due".into(), ts_value(v.resolution_due));
            out.insert("response_breached".into(), json!(v.response_breached));
            out.insert("resolution_breached".into(), json!(v.resolution_breached));
            out.insert("sla_status".into(), json!(v.status));
            out.insert("sla_calendar".into(), json!(cal.map(|c| c.name.clone())));
        }
        _ => {
            for f in ["sla_start", "response_hours", "resolution_hours", "response_due", "resolution_due", "sla_status", "sla_calendar"] {
                out.insert(f.into(), Value::Null);
            }
            out.insert("response_breached".into(), json!(false));
            out.insert("resolution_breached".into(), json!(false));
        }
    }
    out
}

/// The submitted contract covering a job reported on `day`: the customer's, for this equipment
/// (preferred) or all of their equipment, whose term includes the day.
async fn covering_contract(k: &Kernel, ctx: &Ctx, tx: &mut Tx, customer: Uuid, equipment: Option<Uuid>, day: chrono::NaiveDate) -> Result<Option<Doc>> {
    let found: Option<Uuid> = sqlx::query_scalar(
        "select id from e_service_contract where tenant_id = $1 and docstatus = 1 and status <> 'Cancelled' and customer = $2 \
         and (equipment is null or equipment = $3) and start_date <= $4 and end_date >= $4 \
         order by (equipment is not null) desc, start_date desc, id limit 1",
    )
    .bind(ctx.tenant)
    .bind(customer)
    .bind(equipment)
    .bind(day)
    .fetch_optional(&mut **tx)
    .await?;
    match found {
        Some(c) => Ok(Some(get(k, ctx, tx, "ServiceContract", c).await?)),
        None => Ok(None),
    }
}

async fn contract_of(k: &Kernel, ctx: &Ctx, tx: &mut Tx, doc: &Doc) -> Result<Option<Doc>> {
    match id(doc, "service_contract") {
        Some(c) => linked(k, ctx, tx, "ServiceContract", c).await,
        None => Ok(None),
    }
}

// ───────────────────────────── the document hook ─────────────────────────────

#[async_trait]
impl DocHook for WorkOrderHook {
    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        if int(doc, "docstatus") != 0 {
            return Ok(());
        }
        let old = stored(hc, doc).await?;
        if let Some(o) = &old
            && s(o, "status") == Some("Cancelled")
        {
            return Err(Error::invalid("a cancelled work order is final; create a new one for further work"));
        }
        let (k, ctx) = (hc.kernel, hc.ctx);
        let settings = Settings::load(k, ctx, hc.tx).await?;
        let now = Utc::now();

        // The site follows the equipment (or the customer's address) where it is not given.
        let equipment = match id(doc, "equipment") {
            Some(e) => linked(k, ctx, hc.tx, "CustomerEquipment", e).await?,
            None => None,
        };
        if let Some(eq) = &equipment {
            if id(doc, "customer").is_none() {
                set(doc, "customer", eq.get("customer").cloned().unwrap_or(Value::Null));
            }
            for f in ["site_address", "territory"] {
                if s(doc, f).is_none() {
                    set(doc, f, eq.get(f).cloned().unwrap_or(Value::Null));
                }
            }
            if !has(doc, "latitude") && !has(doc, "longitude") && point(eq, "latitude", "longitude").is_some() {
                set(doc, "latitude", eq.get("latitude").cloned().unwrap_or(Value::Null));
                set(doc, "longitude", eq.get("longitude").cloned().unwrap_or(Value::Null));
            }
        }
        if s(doc, "site_address").is_none()
            && let Some(c) = id(doc, "customer")
            && let Some(customer) = linked(k, ctx, hc.tx, "Customer", c).await?
            && let Some(address) = s(&customer, "shipping_address").or(s(&customer, "billing_address"))
        {
            set(doc, "site_address", address.to_string());
        }

        // Coverage: the warranty on the day the problem was reported, and the covering contract.
        let reported = ts(doc, "reported_at").unwrap_or(now);
        let day = local_day(ctx, reported);
        let contract = if s(doc, "contract_due_date").is_some() {
            contract_of(k, ctx, hc.tx, doc).await?
        } else {
            match id(doc, "customer") {
                Some(c) => covering_contract(k, ctx, hc.tx, c, id(doc, "equipment"), day).await?,
                None => None,
            }
        };
        set(doc, "service_contract", contract.as_ref().and_then(|c| c.get("id").cloned()).unwrap_or(Value::Null));
        let warranty = equipment.as_ref().and_then(|e| s(e, "warranty_end")).and_then(|w| parse_date(w).ok()).is_some_and(|end| end >= day);
        let warranty_labour = warranty && equipment.as_ref().is_some_and(|e| b(e, "warranty_covers_labour"));
        set(doc, "under_warranty", warranty);
        set(doc, "parts_covered", warranty || contract.as_ref().is_some_and(|c| b(c, "covers_parts")));
        set(doc, "labour_covered", warranty_labour || contract.as_ref().is_some_and(|c| b(c, "covers_labour")));
        if doc.get("estimated_duration_minutes").is_none_or(Value::is_null) {
            let planned = contract.as_ref().map(|c| int(c, "estimated_duration_minutes")).filter(|m| *m > 0);
            set(doc, "estimated_duration_minutes", planned.unwrap_or(settings.default_duration));
        }

        // A newly chosen template replaces the checklist.
        let template = id(doc, "checklist_template");
        if template.is_some() && old.as_ref().is_none_or(|o| id(o, "checklist_template") != template) {
            let t = get(k, ctx, hc.tx, "ServiceChecklistTemplate", template.unwrap_or_default()).await?;
            let tasks: Vec<Value> = rows(&t, "items")
                .iter()
                .enumerate()
                .map(|(i, r)| {
                    let mut row = Doc::new();
                    row.insert("task".into(), r.get("task").cloned().unwrap_or(Value::Null));
                    row.insert("required".into(), json!(b(r, "required")));
                    row.insert("done".into(), json!(false));
                    new_row(row, i)
                })
                .collect();
            set(doc, "checklist", Value::Array(tasks));
        }
        // Who ticked a task, and when, is recorded by the server.
        let checklist: Vec<Value> = rows(doc, "checklist")
            .into_iter()
            .map(|mut r| {
                if !b(&r, "done") {
                    r.insert("done_by".into(), Value::Null);
                    r.insert("done_at".into(), Value::Null);
                } else if s(&r, "done_at").is_none() {
                    r.insert("done_by".into(), json!(ctx.email.to_lowercase()));
                    r.insert("done_at".into(), ts_value(now));
                }
                Value::Object(r)
            })
            .collect();
        set(doc, "checklist", Value::Array(checklist));

        // Labour: the technician defaults to the user; hours by the billing step; the
        // technician's rates as they were when the time was entered.
        let me = my_technician(k, ctx, hc.tx).await?;
        let mut technicians: HashMap<Uuid, Doc> = HashMap::new();
        let mut labour = rows(doc, "labour");
        for r in labour.iter_mut() {
            if id(r, "technician").is_none()
                && let Some(t) = me.as_ref().and_then(|m| m.get("id"))
            {
                r.insert("technician".into(), t.clone());
                if let Some(n) = me.as_ref().and_then(|m| m.get("technician_name")) {
                    r.insert("technician_name".into(), n.clone());
                }
            }
            if let (Some(from), Some(to)) = (ts(r, "from_time"), ts(r, "to_time")) {
                r.insert("hours".into(), money(logic::labour_hours(from, to, settings.labour_step)));
            }
            let before = row_by_id(old.as_ref(), "labour", r);
            let fresh = before.as_ref().is_none_or(|o| id(o, "technician") != id(r, "technician"));
            if let Some(t) = id(r, "technician")
                && fresh
            {
                if let std::collections::hash_map::Entry::Vacant(e) = technicians.entry(t) {
                    e.insert(get(k, ctx, hc.tx, "Technician", t).await?);
                }
                r.insert("bill_rate".into(), money(d(&technicians[&t], "bill_rate")));
                r.insert("cost_rate".into(), money(d(&technicians[&t], "hourly_cost")));
            }
        }
        // A task's price is the price book's when it is added (or its task changes), kept after that whatever the
        // price book says or the caller sends; a task no longer in the price book is not added.
        let mut task_errors = Vec::new();
        let mut tasks = rows(doc, "tasks");
        for (i, r) in tasks.iter_mut().enumerate() {
            let before = row_by_id(old.as_ref(), "tasks", r);
            match (&before, id(r, "task")) {
                (Some(o), t) if id(o, "task") == t => {
                    r.insert("price".into(), o.get("price").cloned().unwrap_or(Value::Null));
                }
                (_, Some(t)) => {
                    let task = get(k, ctx, hc.tx, "ServiceTask", t).await?;
                    if before.is_none() && !b(&task, "active") {
                        task_errors.push(FieldError::new("task", "is no longer in the price book").in_row("tasks", i));
                    }
                    r.insert("price".into(), money(d(&task, "price")));
                }
                (_, None) => {}
            }
        }
        if !task_errors.is_empty() {
            return Err(Error::Validation(task_errors));
        }
        set(doc, "tasks", Value::Array(tasks.into_iter().map(Value::Object).collect()));

        // Parts come from the user's van, else the lead technician's, else the default warehouse.
        let lead_van = match rows(doc, "crew").first().and_then(|c| id(c, "technician")) {
            Some(t) => linked(k, ctx, hc.tx, "Technician", t).await?.and_then(|t| id(&t, "van_warehouse")),
            None => None,
        };
        let van = me.as_ref().and_then(|m| id(m, "van_warehouse")).or(lead_van).or(settings.default_warehouse);
        let parts: Vec<Value> = rows(doc, "parts")
            .into_iter()
            .map(|mut r| {
                if id(&r, "warehouse").is_none()
                    && let Some(w) = van
                {
                    r.insert("warehouse".into(), json!(w.to_string()));
                }
                Value::Object(r)
            })
            .collect();
        set(doc, "parts", Value::Array(parts));
        let hours: Decimal = labour.iter().map(|r| d(r, "hours")).sum();
        let billable: Decimal = labour.iter().filter(|r| b(r, "billable")).map(|r| d(r, "hours")).sum();
        let cost: Decimal = labour.iter().map(|r| round(d(r, "hours") * d(r, "cost_rate"), 2)).sum();
        set(doc, "labour", Value::Array(labour.into_iter().map(Value::Object).collect()));
        set(doc, "labour_hours", money(hours));
        set(doc, "billable_hours", money(billable));
        set(doc, "labour_cost", money(cost));
        set(doc, "expense_total", money(rows(doc, "expenses").iter().map(|r| d(r, "amount")).sum()));

        // The signature is dated when it is given.
        let signature = s(doc, "customer_signature").map(str::to_string);
        if signature.is_none() {
            set(doc, "signed_at", Value::Null);
        } else if old.as_ref().is_none_or(|o| s(o, "customer_signature").map(str::to_string) != signature) || s(doc, "signed_at").is_none() {
            set(doc, "signed_at", ts_value(now));
        }

        let cal = calendar_of(hc.tx, ctx.tenant, &settings, contract.as_ref()).await?;
        doc.extend(sla_fields(&settings, contract.as_ref(), doc, &ctx.schema.timezone, now, cal.as_ref()));
        Ok(())
    }

    async fn validate(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if int(doc, "docstatus") != 0 {
            return Ok(());
        }
        let old = stored(hc, doc).await?;
        let mut errors = Vec::new();
        match &old {
            Some(o) if o.get("reported_at") != doc.get("reported_at") && !hc.ctx.is_system => {
                errors.push(FieldError::new("reported_at", "cannot be changed once the work order exists"))
            }
            None if ts(doc, "reported_at").is_some_and(|t| t > Utc::now() + Duration::minutes(5)) => {
                errors.push(FieldError::new("reported_at", "cannot be in the future"))
            }
            _ => {}
        }
        if let Some(e) = id(doc, "equipment")
            && let Some(eq) = linked(hc.kernel, hc.ctx, hc.tx, "CustomerEquipment", e).await?
            && id(&eq, "customer") != id(doc, "customer")
        {
            errors.push(FieldError::new("equipment", "belongs to another customer"));
        }
        if let Err(Error::Validation(e)) = coordinates(doc) {
            errors.extend(e);
        }
        // Time is recorded for the assigned technicians, each by themselves (dispatchers for anyone).
        let crew: Vec<Uuid> = rows(doc, "crew").iter().filter_map(|r| id(r, "technician")).collect();
        let me = if crate::is_dispatcher(hc.ctx) { None } else { Some(my_technician(hc.kernel, hc.ctx, hc.tx).await?.and_then(|t| id(&t, "id"))) };
        for (i, r) in rows(doc, "labour").iter().enumerate() {
            let before = row_by_id(old.as_ref(), "labour", r);
            let changed = before.as_ref().is_none_or(|o| ["technician", "from_time", "to_time", "billable"].iter().any(|f| o.get(*f) != r.get(*f)));
            if !changed {
                continue;
            }
            match id(r, "technician") {
                None => errors.push(FieldError::new("technician", "choose the technician").in_row("labour", i)),
                Some(t) if !crew.contains(&t) => {
                    errors.push(FieldError::new("technician", "is not assigned to this work order; schedule them first").in_row("labour", i))
                }
                Some(t) if me.as_ref().is_some_and(|m| *m != Some(t)) => {
                    errors.push(FieldError::new("technician", "you can only record your own time").in_row("labour", i))
                }
                _ => {}
            }
            // Time is what was worked: not later than now (five minutes' slack for a device's clock
            // a little ahead). That it ends after it starts is the package's rule.
            if ts(r, "to_time").is_some_and(|to| to > Utc::now() + Duration::minutes(5)) {
                errors.push(FieldError::new("to_time", "is still to come: record time once it is worked").in_row("labour", i));
            }
        }
        let signature = s(doc, "customer_signature");
        if let Some(sig) = signature
            && old.as_ref().is_none_or(|o| s(o, "customer_signature") != signature)
            && !signature_file_ok(hc, sig).await?
        {
            errors.push(FieldError::new("customer_signature", "must be an uploaded image (/files/<id> from /api/files)"));
        }
        if errors.is_empty() { Ok(()) } else { Err(Error::Validation(errors)) }
    }

    async fn before_submit(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        let status = s(doc, "status").unwrap_or("New").to_string();
        if status != "On Site" {
            return Err(Error::invalid(format!("a work order is completed on site; it is {status} (arrive first)")));
        }
        let settings = Settings::load(hc.kernel, hc.ctx, hc.tx).await?;
        let mut errors = Vec::new();
        if settings.require_checklist {
            for (i, r) in rows(doc, "checklist").iter().enumerate() {
                if b(r, "required") && !b(r, "done") {
                    errors.push(FieldError::new("done", format!("required task not done: {}", s(r, "task").unwrap_or_default())).in_row("checklist", i));
                }
            }
        }
        // Signed through Sign (the connector): the sealed PDF stands for the drawn signature, and Sign's event wrote signed_by.
        let through_sign = s(doc, "fss_status") == Some("Signed");
        if settings.require_signature && !through_sign {
            if s(doc, "customer_signature").is_none() {
                errors.push(FieldError::new("customer_signature", "the customer's signature is required to complete the work order"));
            }
            if s(doc, "signed_by").is_none() {
                errors.push(FieldError::new("signed_by", "the name of the person who signed is required"));
            }
        }
        let co = company(hc.kernel, hc.ctx, hc.tx, id(doc, "company").ok_or_else(|| Error::field("company", "is required"))?).await?;
        errors.extend(check_stock(hc, &co, doc).await?);
        if !errors.is_empty() {
            return Err(Error::Validation(errors));
        }
        let now = Utc::now();
        let wo = id(doc, "id").ok_or_else(|| Error::internal("work order without id"))?;
        let visits: i64 =
            sqlx::query_scalar("select count(*) from e_service_appointment where tenant_id = $1 and work_order = $2 and actual_start is not null")
                .bind(hc.ctx.tenant)
                .bind(wo)
                .fetch_one(&mut **hc.tx)
                .await?;
        set(doc, "status", "Completed");
        set(doc, "completed_at", ts_value(now));
        set(doc, "visits", visits);
        set(doc, "first_time_fix", visits == 1);
        let contract = contract_of(hc.kernel, hc.ctx, hc.tx, doc).await?;
        let cal = calendar_of(hc.tx, hc.ctx.tenant, &settings, contract.as_ref()).await?;
        doc.extend(sla_fields(&settings, contract.as_ref(), doc, &hc.ctx.schema.timezone, now, cal.as_ref()));
        Ok(())
    }

    async fn on_submit(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let wo = id(doc, "id").ok_or_else(|| Error::internal("work order without id"))?;
        issue_parts(hc, doc).await?;
        appointment::close_for_completion(hc.kernel, hc.ctx, hc.tx, wo).await?;
        if let Some(e) = id(doc, "equipment") {
            let mut v = Doc::new();
            v.insert("last_service_date".into(), json!(hc.ctx.today().to_string()));
            hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, "CustomerEquipment", e, v).await?;
        }
        refresh(hc.kernel, hc.ctx, hc.tx, wo, None).await?;
        // A work order is submitted once, under its row lock: its customer is told once.
        let done = get(hc.kernel, hc.ctx, hc.tx, "ServiceWorkOrder", wo).await?;
        appointment::tell_customer(hc.kernel, hc.ctx, hc.tx, &done, "field_service.work_done", json!({})).await?;
        let settings = Settings::load(hc.kernel, hc.ctx, hc.tx).await?;
        if settings.auto_invoice {
            let fresh = get(hc.kernel, hc.ctx, hc.tx, "ServiceWorkOrder", wo).await?;
            // A configuration gap must not keep the technician from completing: say so instead.
            match invoice::lines(hc.kernel, hc.ctx, hc.tx, &fresh, &settings).await {
                Ok(lines) => {
                    invoice::insert(hc, &fresh, lines).await?;
                }
                Err(e) => {
                    let note = format!("{} was completed but not invoiced automatically: {e}", label(&fresh));
                    notify::user(hc.tx, hc.ctx.tenant, hc.ctx.user, &note, "ServiceWorkOrder", wo).await?;
                }
            }
        }
        Ok(())
    }

    async fn before_cancel(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if let Some(inv) = id(doc, "sales_invoice") {
            let number = linked(hc.kernel, hc.ctx, hc.tx, "SalesInvoice", inv).await?.and_then(|i| s(&i, "number").map(str::to_string));
            return Err(Error::invalid(format!("cancel or delete sales invoice {} first", number.unwrap_or_else(|| "(draft)".into()))));
        }
        Ok(())
    }

    /// Reverses a completion: the parts go back to stock (the Material Issue is cancelled).
    async fn on_cancel(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let wo = id(doc, "id").ok_or_else(|| Error::internal("work order without id"))?;
        // The entries ERP made for each part go back through its `cancel_issue`, once each (a repeat answers the same).
        let mut entries: Vec<Uuid> = rows(doc, "parts").iter().filter_map(|r| id(r, "stock_entry")).collect();
        entries.extend(id(doc, "stock_entry"));
        entries.sort();
        entries.dedup();
        if !entries.is_empty() {
            // Giving this work order's own issues back is cancelling it: the right is asked here, before ERP is.
            hc.ctx.require("ServiceWorkOrder", Action::Cancel)?;
            let co = company(hc.kernel, hc.ctx, hc.tx, id(doc, "company").ok_or_else(|| Error::field("company", "is required"))?).await?;
            for se in entries {
                crate::erp::cancel_issue(hc.kernel, hc.ctx, hc.tx, co.id, wo, se).await?;
            }
        }
        let mut v = Doc::new();
        v.insert("status".into(), json!("Cancelled"));
        v.insert("cancelled_at".into(), ts_value(Utc::now()));
        hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, "ServiceWorkOrder", wo, v).await
    }

    async fn before_delete(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let wo = id(doc, "id").ok_or_else(|| Error::internal("work order without id"))?;
        let visits: i64 = sqlx::query_scalar("select count(*) from e_service_appointment where tenant_id = $1 and work_order = $2")
            .bind(hc.ctx.tenant)
            .bind(wo)
            .fetch_one(&mut **hc.tx)
            .await?;
        if visits > 0 {
            return Err(Error::invalid("this work order has appointments; cancel it instead of deleting it"));
        }
        // The request it came from can be converted again.
        if let Some(r) = id(doc, "service_request") {
            let mut v = Doc::new();
            v.insert("status".into(), json!("Open"));
            v.insert("work_order".into(), Value::Null);
            hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, "ServiceRequest", r, v).await?;
        }
        Ok(())
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> Result<Option<Value>> {
        let out = match name {
            "suggest_technicians" => dispatch::suggest(hc, doc, params).await?,
            "schedule" => appointment::schedule(hc, doc, params).await?,
            "dispatch" => appointment::advance(hc, doc, "Dispatched", params).await?,
            "start_travel" => appointment::advance(hc, doc, "En Route", params).await?,
            "arrive" => appointment::advance(hc, doc, "On Site", params).await?,
            "complete" => {
                let wo = id(doc, "id").ok_or_else(|| Error::internal("work order without id"))?;
                let held = held_at(params, ts(doc, "arrived_at"))?;
                let mut done = hc.kernel.submit_tx(hc.ctx, hc.tx, "ServiceWorkOrder", wo, None).await?;
                if let Some(at) = held {
                    done = completed_at(hc, done, at).await?;
                }
                json!({"status": done.get("status"), "stock_entry": done.get("stock_entry"), "sales_invoice": done.get("sales_invoice"),
                       "first_time_fix": done.get("first_time_fix")})
            }
            "cancel_work_order" => cancel(hc, doc, params).await?,
            "hold" => hold(hc, doc, params).await?,
            "create_follow_up" => follow_up(hc, doc, params).await?,
            "resume" => {
                require_dispatcher(hc.ctx, "resume work orders")?;
                let wo = id(doc, "id").ok_or_else(|| Error::internal("work order without id"))?;
                end_hold(hc.kernel, hc.ctx, hc.tx, doc, Utc::now()).await?;
                refresh(hc.kernel, hc.ctx, hc.tx, wo, None).await?;
                let w = get(hc.kernel, hc.ctx, hc.tx, "ServiceWorkOrder", wo).await?;
                json!({"on_hold": b(&w, "on_hold"), "sla_status": w.get("sla_status"), "response_due": w.get("response_due"), "resolution_due": w.get("resolution_due")})
            }
            "create_invoice" => invoice::create(hc, doc).await?,
            _ => return Ok(None),
        };
        Ok(Some(out))
    }
}

/// Whether a `/files/<id>` value names an uploaded image of this workspace.
async fn signature_file_ok(hc: &mut HookCtx<'_>, value: &str) -> Result<bool> {
    let Some(file) = value.strip_prefix("/files/").and_then(|f| Uuid::try_parse(f).ok()) else { return Ok(false) };
    let ctype: Option<String> = sqlx::query_scalar("select content_type from file_object where tenant_id = $1 and id = $2")
        .bind(hc.ctx.tenant)
        .bind(file)
        .fetch_optional(&mut **hc.tx)
        .await?;
    Ok(ctype.is_some_and(|c| c.starts_with("image/")))
}

/// Parts of stock items need a warehouse, matching serial numbers and (unless the company allows
/// negative stock) enough stock. The stock engine checks again under its lock when posting;
/// this answers per row first.
async fn check_stock(hc: &mut HookCtx<'_>, co: &Company, doc: &Doc) -> Result<Vec<FieldError>> {
    // The question to ERP below is asked as the engine: only a person who may complete THIS work order gets it asked.
    hc.ctx.require("ServiceWorkOrder", Action::Submit)?;
    let mut errors = Vec::new();
    let mut need: BTreeMap<(Uuid, Uuid), (Decimal, Vec<usize>)> = BTreeMap::new();
    for (i, r) in rows(doc, "parts").iter().enumerate() {
        let Some(item) = id(r, "item") else { continue };
        let it = get(hc.kernel, hc.ctx, hc.tx, "Item", item).await?;
        if !b(&it, "is_stock_item") {
            continue;
        }
        let Some(wh) = id(r, "warehouse") else {
            errors.push(FieldError::new("warehouse", "choose the warehouse the part comes from").in_row("parts", i));
            continue;
        };
        let serials = crate::erp::serials(s(r, "serial_no"));
        if b(&it, "has_serial_no") && Decimal::from(serials.len()) != d(r, "qty") {
            errors.push(
                FieldError::new(
                    "serial_no",
                    format!("{} is serialized: give {} serial number(s)", s(&it, "item_code").unwrap_or_default(), d(r, "qty").normalize()),
                )
                .in_row("parts", i),
            );
        }
        if b(&it, "has_batch_no") && s(r, "batch_no").is_none() {
            errors.push(FieldError::new("batch_no", "this item is batch-tracked: give the batch number").in_row("parts", i));
        }
        let e = need.entry((item, wh)).or_default();
        e.0 += d(r, "qty");
        e.1.push(i);
    }
    if co.allow_negative_stock {
        return Ok(errors);
    }
    // ERP says what is on hand, for the work order's own parts and warehouses only; the person is told enough or not enough,
    // never the quantity. A query through the gate reads as the person asking (the platform runs only a change as the
    // app's use), and a technician reads no stock, so this one question is asked as the engine; nothing but this answer's
    // enough-or-not leaves it (field-service-STATE.md, "stock_available").
    let wanted: Vec<(Uuid, Uuid)> = need.keys().copied().collect();
    let on_hand = crate::erp::available(hc.kernel, &elevated(hc.ctx), hc.tx, co.id, &wanted).await?;
    for ((item, wh), (qty, idxs)) in need {
        let available = on_hand.get(&(item, wh)).copied().unwrap_or_default();
        if available < qty {
            let w = get(hc.kernel, hc.ctx, hc.tx, "Warehouse", wh).await?;
            let msg = format!("not enough stock in {}: {} needed", s(&w, "warehouse_name").unwrap_or_default(), qty.normalize());
            errors.extend(idxs.into_iter().map(|i| FieldError::new("qty", msg.clone()).in_row("parts", i)));
        }
    }
    Ok(errors)
}

/// The parts of stock items leave stock through ERP's `issue_stock` (valued and posted by ERP, offset to cost of goods
/// sold), one call for each part row under a key made of the work order and the row, so completing again, or a retry
/// after a lost answer, issues once; the value issued is written back to each part and ERP's stock entry is named on it.
async fn issue_parts(hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
    // ERP's operation acts under this app's granted use: whether this person may complete THIS work order is asked here, and
    // only this work order's own parts, from the warehouses its rows name, are sent.
    hc.ctx.require("ServiceWorkOrder", Action::Submit)?;
    let wo = id(doc, "id").ok_or_else(|| Error::internal("work order without id"))?;
    let co = company(hc.kernel, hc.ctx, hc.tx, id(doc, "company").ok_or_else(|| Error::field("company", "is required"))?).await?;
    let sctx = sys(hc.ctx);
    let mut total = Decimal::ZERO;
    let mut first: Option<Uuid> = None;
    for r in rows(doc, "parts") {
        let Some(item) = id(&r, "item") else { continue };
        if !b(&get(hc.kernel, hc.ctx, hc.tx, "Item", item).await?, "is_stock_item") {
            continue;
        }
        let part = id(&r, "id").ok_or_else(|| Error::internal("part without id"))?;
        let warehouse = id(&r, "warehouse").ok_or_else(|| Error::field("warehouse", "choose the warehouse the part comes from"))?;
        let qty = r.get("qty").cloned().unwrap_or(Value::Null);
        let line = crate::erp::Line { item, qty: &qty, batch: s(&r, "batch_no"), serial: s(&r, "serial_no") };
        let issued = crate::erp::issue_stock(hc.kernel, hc.ctx, hc.tx, co.id, warehouse, wo, &label(doc), part, line).await?;
        let mut v = Doc::new();
        v.insert("cost".into(), money(issued.value));
        v.insert("stock_entry".into(), json!(issued.entry.to_string()));
        hc.kernel.set_child_values_tx(&sctx, hc.tx, "ServiceWorkOrder", "parts", part, v).await?;
        total += issued.value;
        first.get_or_insert(issued.entry);
    }
    let Some(entry) = first else { return Ok(()) };
    let mut v = Doc::new();
    v.insert("stock_entry".into(), json!(entry.to_string()));
    v.insert("parts_cost".into(), money(total));
    hc.kernel.set_values_tx(&sctx, hc.tx, "ServiceWorkOrder", wo, v).await
}

/// `cancel_work_order`: the job will not be done. Open appointments are cancelled (freeing the
/// technicians' time) and the SLA clock stops.
/// A completion held on a phone without a connection is stamped when it was done, the SLA verdict
/// judged by that time and not by when it was sent, and the equipment last serviced that day.
async fn completed_at(hc: &mut HookCtx<'_>, done: Doc, at: Ts) -> Result<Doc> {
    let wo = id(&done, "id").ok_or_else(|| Error::internal("work order without id"))?;
    let mut doc = done.clone();
    set(&mut doc, "completed_at", ts_value(at));
    let settings = Settings::load(hc.kernel, hc.ctx, hc.tx).await?;
    let contract = contract_of(hc.kernel, hc.ctx, hc.tx, &doc).await?;
    let cal = calendar_of(hc.tx, hc.ctx.tenant, &settings, contract.as_ref()).await?;
    let mut values = sla_fields(&settings, contract.as_ref(), &doc, &hc.ctx.schema.timezone, at, cal.as_ref());
    values.insert("completed_at".into(), ts_value(at));
    hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, "ServiceWorkOrder", wo, delta(&done, values)).await?;
    if let Some(e) = id(&done, "equipment") {
        let mut v = Doc::new();
        v.insert("last_service_date".into(), json!(local_day(hc.ctx, at).to_string()));
        hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, "CustomerEquipment", e, v).await?;
    }
    get(hc.kernel, hc.ctx, hc.tx, "ServiceWorkOrder", wo).await
}

/// What a follow-up takes from the job it follows (the rest is derived on save, or left out: the checklist, parts,
/// time, expenses, signature, contract and schedule are the new job's own).
const FOLLOWED: [&str; 10] =
    ["company", "customer", "contact_name", "contact_email", "contact_phone", "equipment", "site_address", "latitude", "longitude", "territory"];

/// `create_follow_up`: a new work order for this job's customer and site, naming it, made by the engine in the
/// caller's name once the caller is found on the job's crew or dispatching (a technician has no right to create
/// work orders, and must not get one). It is New and counts its service level from now.
async fn follow_up(hc: &mut HookCtx<'_>, doc: &Doc, params: &Value) -> Result<Value> {
    appointment::require_crew_or_dispatcher(hc.ctx, doc)?;
    let job = id(doc, "id").ok_or_else(|| Error::internal("work order without id"))?;
    let description = params
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .ok_or_else(|| Error::field("description", "say what is to be done"))?;
    if description.chars().count() > 20000 {
        return Err(Error::field("description", "at most 20000 characters"));
    }
    let choice = |key: &str, options: &[&str]| -> Result<Option<String>> {
        match params.get(key).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty()) {
            Some(v) if options.contains(&v) => Ok(Some(v.to_string())),
            Some(_) => Err(Error::field(key, format!("use one of: {}", options.join(", ")))),
            None => Ok(None),
        }
    };
    let work_type = choice("work_type", &["Repair", "Installation", "Maintenance", "Inspection"])?;
    let priority = choice("priority", &logic::PRIORITIES)?;
    let mut input = Doc::new();
    for f in FOLLOWED {
        if has(doc, f) {
            input.insert(f.into(), doc.get(f).cloned().unwrap_or(Value::Null));
        }
    }
    let skills: Vec<Value> = rows(doc, "required_skills").iter().filter_map(|r| r.get("skill").cloned()).map(|skill| json!({"skill": skill})).collect();
    input.insert("required_skills".into(), Value::Array(skills));
    input.insert("description".into(), json!(description));
    input.insert("work_type".into(), json!(work_type.as_deref().or(s(doc, "work_type"))));
    input.insert("priority".into(), json!(priority.as_deref().or(s(doc, "priority"))));
    input.insert("parent_work_order".into(), json!(job.to_string()));
    let made = hc.kernel.insert_tx(&elevated(hc.ctx), hc.tx, "ServiceWorkOrder", input).await?;
    Ok(ferrum_domain::flow::created("ServiceWorkOrder", &made))
}

/// Reasons a work order waits (the `reason` options of `ServiceWorkOrderHold`).
const HOLD_REASONS: [&str; 3] = ["Waiting for Customer", "Waiting for Parts", "Other"];

/// `hold`: the work order waits (for the customer, for parts) from now, and its service-level clock stops
/// until it is resumed. Its visits are not changed. Once at a time: the action's condition, under its row lock.
async fn hold(hc: &mut HookCtx<'_>, doc: &Doc, params: &Value) -> Result<Value> {
    require_dispatcher(hc.ctx, "put work orders on hold")?;
    let wo = id(doc, "id").ok_or_else(|| Error::internal("work order without id"))?;
    let reason =
        params.get("reason").and_then(Value::as_str).filter(|r| HOLD_REASONS.contains(r)).ok_or_else(|| Error::field("reason", "choose why it waits"))?;
    let note = params.get("note").and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty());
    if note.is_some_and(|n| n.chars().count() > 300) {
        return Err(Error::field("note", "at most 300 characters"));
    }
    let mut holds = rows(doc, "holds");
    let mut row = Doc::new();
    row.insert("reason".into(), json!(reason));
    row.insert("note".into(), json!(note));
    row.insert("from_time".into(), ts_value(Utc::now()));
    row.insert("held_by".into(), json!(hc.ctx.email.to_lowercase()));
    holds.push(row);
    let sctx = sys(hc.ctx);
    hc.kernel.set_child_rows_tx(&sctx, hc.tx, "ServiceWorkOrder", "holds", wo, holds.into_iter().map(fresh_row).collect()).await?;
    hc.kernel.set_values_tx(&sctx, hc.tx, "ServiceWorkOrder", wo, Doc::from_iter([("on_hold".to_string(), json!(true))])).await?;
    refresh(hc.kernel, hc.ctx, hc.tx, wo, None).await?;
    let w = get(hc.kernel, hc.ctx, hc.tx, "ServiceWorkOrder", wo).await?;
    Ok(json!({"on_hold": b(&w, "on_hold"), "sla_status": w.get("sla_status")}))
}

/// A hold row as written again (the table is rewritten whole): its values without the row's own keys.
fn fresh_row(r: Doc) -> Doc {
    ["reason", "note", "from_time", "to_time", "held_by"].iter().map(|f| (f.to_string(), r.get(*f).cloned().unwrap_or(Value::Null))).collect()
}

/// Ends a work order's open hold at `at` (never before it began), when it is on hold. Resuming, arriving and
/// cancelling end it; the caller re-judges the service level.
pub(crate) async fn end_hold(k: &Kernel, ctx: &Ctx, tx: &mut Tx, doc: &Doc, at: Ts) -> Result<()> {
    if !b(doc, "on_hold") {
        return Ok(());
    }
    let wo = id(doc, "id").ok_or_else(|| Error::internal("work order without id"))?;
    let holds: Vec<Doc> = rows(doc, "holds")
        .into_iter()
        .map(|mut h| {
            if s(&h, "to_time").is_none() {
                let end = ts(&h, "from_time").map_or(at, |from| at.max(from));
                h.insert("to_time".into(), ts_value(end));
            }
            fresh_row(h)
        })
        .collect();
    let sctx = sys(ctx);
    k.set_child_rows_tx(&sctx, tx, "ServiceWorkOrder", "holds", wo, holds).await?;
    k.set_values_tx(&sctx, tx, "ServiceWorkOrder", wo, Doc::from_iter([("on_hold".to_string(), json!(false))])).await
}

async fn cancel(hc: &mut HookCtx<'_>, doc: &Doc, params: &Value) -> Result<Value> {
    require_dispatcher(hc.ctx, "cancel work orders")?;
    let wo = id(doc, "id").ok_or_else(|| Error::internal("work order without id"))?;
    let reason = params.get("reason").and_then(Value::as_str).map(str::trim).filter(|r| !r.is_empty());
    if reason.is_some_and(|r| r.chars().count() > 2000) {
        return Err(Error::field("reason", "at most 2000 characters"));
    }
    let told = appointment::cancel_open(hc.kernel, hc.ctx, hc.tx, wo).await?;
    end_hold(hc.kernel, hc.ctx, hc.tx, doc, Utc::now()).await?;
    let mut v = Doc::new();
    v.insert("status".into(), json!("Cancelled"));
    v.insert("cancelled_at".into(), ts_value(Utc::now()));
    v.insert("cancellation_reason".into(), json!(reason));
    hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, "ServiceWorkOrder", wo, v).await?;
    refresh(hc.kernel, hc.ctx, hc.tx, wo, None).await?;
    notify::emails(hc.tx, hc.ctx.tenant, &told, &format!("{} was cancelled", label(doc)), "ServiceWorkOrder", wo).await?;
    Ok(json!({"status": "Cancelled"}))
}

// ───────────────────────────── refresh ─────────────────────────────

/// Re-derives what follows from a work order's appointments and the clock: the crew (everyone on
/// a non-cancelled appointment, who then sees the work order), the current appointment and its
/// times, the status of an open work order (the most advanced active appointment; New without
/// one) and the SLA verdict. Only changed values are written, without a new version. `exclude`
/// leaves out an appointment about to be deleted.
pub async fn refresh(k: &Kernel, ctx: &Ctx, tx: &mut Tx, wo: Uuid, exclude: Option<Uuid>) -> Result<()> {
    let sctx = sys(ctx);
    // Locked: refreshes of one work order queue, so its crew is never written twice at once.
    let doc = k.get_tx(&sctx, tx, "ServiceWorkOrder", wo, true).await?;
    let visits = appointment::of_work_order(tx, ctx, wo, exclude).await?;

    let mut crew: Vec<(Uuid, Option<String>, Option<String>)> = Vec::new();
    for v in visits.iter().filter(|v| v.status != "Cancelled") {
        for t in &v.technicians {
            if !crew.iter().any(|c| c.0 == t.0) {
                crew.push(t.clone());
            }
        }
    }
    let stored: Vec<(Uuid, Option<String>, Option<String>)> = rows(&doc, "crew")
        .iter()
        .filter_map(|r| Some((id(r, "technician")?, s(r, "technician_name").map(str::to_string), s(r, "user_email").map(str::to_string))))
        .collect();
    if stored != crew {
        let rows = crew
            .iter()
            .map(|(t, name, email)| {
                Doc::from_iter([
                    ("technician".to_string(), json!(t.to_string())),
                    ("technician_name".to_string(), json!(name)),
                    ("user_email".to_string(), json!(email)),
                ])
            })
            .collect();
        k.set_child_rows_tx(&sctx, tx, "ServiceWorkOrder", "crew", wo, rows).await?;
    }

    let rank = |st: &str| appointment::ACTIVE.iter().position(|a| *a == st);
    let current = visits.iter().filter(|v| rank(&v.status).is_some()).max_by(|a, b| rank(&a.status).cmp(&rank(&b.status)).then(b.start.cmp(&a.start)));
    let shown = current.or_else(|| if int(&doc, "docstatus") == 1 { visits.iter().filter(|v| v.status != "Cancelled").max_by_key(|v| v.start) } else { None });
    let mut values = Doc::new();
    values.insert("current_appointment".into(), shown.map_or(Value::Null, |v| json!(v.id.to_string())));
    values.insert("scheduled_start".into(), opt_ts(shown.map(|v| v.start)));
    values.insert("scheduled_end".into(), opt_ts(shown.map(|v| v.end)));
    if int(&doc, "docstatus") == 0 && s(&doc, "status") != Some("Cancelled") {
        values.insert("status".into(), json!(current.map_or("New", |v| v.status.as_str())));
    }
    if int(&doc, "docstatus") == 0 {
        let settings = Settings::load(k, ctx, tx).await?;
        let contract = contract_of(k, ctx, tx, &doc).await?;
        let cal = calendar_of(tx, ctx.tenant, &settings, contract.as_ref()).await?;
        let mut merged = doc.clone();
        merged.extend(values.clone());
        values.extend(sla_fields(&settings, contract.as_ref(), &merged, &ctx.schema.timezone, Utc::now(), cal.as_ref()));
    }
    let changed = delta(&doc, values);
    if !changed.is_empty() {
        k.set_values_tx(&sctx, tx, "ServiceWorkOrder", wo, changed).await?;
    }
    Ok(())
}

/// Maintenance: SLA verdicts move with time. Open work orders past a quarter-left point of a
/// pending deadline are re-judged under their row lock; a new breach is announced to the crew
/// and the work order's creator and published as `ServiceWorkOrder.updated` (automations,
/// webhooks). Safe on several replicas at once.
pub async fn refresh_slas(k: &Kernel, ctx: &Ctx) -> Result<usize> {
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "select id from e_service_work_order where tenant_id = $1 and docstatus = 0 and status <> 'Cancelled' and sla_start is not null \
           and not coalesce(on_hold, false) and ( \
           (arrived_at is null and not response_breached and response_due - (response_due - sla_start) / 4 <= now()) \
           or (completed_at is null and not resolution_breached and resolution_due - (resolution_due - sla_start) / 4 <= now())) \
         order by id limit 5000",
    )
    .bind(ctx.tenant)
    .fetch_all(&mut *tx)
    .await?;
    let settings = Settings::load(k, ctx, &mut tx).await?;
    tx.commit().await?;
    let ent = k.entity(ctx, "ServiceWorkOrder")?;
    // Each named calendar is read once per run.
    let mut calendars: HashMap<String, Option<Calendar>> = HashMap::new();
    let mut changed = 0;
    for chunk in ids.chunks(100) {
        let mut tx = k.db.tenant_tx(ctx.tenant).await?;
        for &wo in chunk {
            let Some(doc) = ferrum_kernel::store::load(&mut tx, &ctx.schema, &ent, ctx.tenant, wo, true).await? else { continue };
            if int(&doc, "docstatus") != 0 || !s(&doc, "status").is_some_and(|st| OPEN.contains(&st)) {
                continue;
            }
            let contract = contract_of(k, ctx, &mut tx, &doc).await?;
            let cal = match calendar_name(&settings, contract.as_ref()) {
                Some(name) => {
                    if !calendars.contains_key(&name) {
                        let loaded = ferrum_kernel::load_calendar(&mut tx, ctx.tenant, &name).await?;
                        calendars.insert(name.clone(), loaded);
                    }
                    calendars.get(&name).cloned().flatten()
                }
                None => None,
            };
            let values = delta(&doc, sla_fields(&settings, contract.as_ref(), &doc, &ctx.schema.timezone, Utc::now(), cal.as_ref()));
            if values.is_empty() {
                continue;
            }
            // What the change replaced, as the kernel's own `updated` events carry it, so a condition can compare.
            let was: Doc = values.keys().map(|f| (f.clone(), doc.get(f).cloned().unwrap_or(Value::Null))).collect();
            let breached = values.get("sla_status") == Some(&json!("Breached"));
            k.set_values_tx(ctx, &mut tx, "ServiceWorkOrder", wo, values).await?;
            if breached {
                let title = format!("SLA breached on {}", label(&doc));
                let crew: Vec<String> = rows(&doc, "crew").iter().filter_map(|r| s(r, "user_email").map(str::to_string)).collect();
                notify::emails(&mut tx, ctx.tenant, &crew, &title, "ServiceWorkOrder", wo).await?;
                if let Some(creator) = id(&doc, "created_by") {
                    notify::user(&mut tx, ctx.tenant, creator, &title, "ServiceWorkOrder", wo).await?;
                }
            }
            let fresh = ferrum_kernel::store::load(&mut tx, &ctx.schema, &ent, ctx.tenant, wo, false).await?;
            let payload = json!({"entity": "ServiceWorkOrder", "id": wo, "event": "updated", "actor": Value::Null, "depth": ctx.depth,
                                 "request_id": ctx.request_id, "doc": fresh, "was": was});
            outbox::enqueue(&mut tx, ctx.tenant, "ServiceWorkOrder.updated", Some("ServiceWorkOrder"), Some(wo), payload).await?;
            changed += 1;
        }
        tx.commit().await?;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn settings() -> Settings {
        let mut sla = HashMap::new();
        sla.insert("High".to_string(), (Decimal::from(4), Decimal::from(24)));
        Settings {
            labour_item: None,
            expense_item: None,
            callout_item: None,
            callout_charge: Decimal::ZERO,
            labour_step: 1,
            speed_kmh: Decimal::from(40),
            default_duration: 60,
            default_warehouse: None,
            require_checklist: true,
            require_signature: true,
            auto_invoice: false,
            notify_customer: true,
            public_requests: false,
            tracking_days: 30,
            sla,
            default_hours: vec![],
            sla_calendar: None,
        }
    }

    fn doc(v: Value) -> Doc {
        v.as_object().cloned().unwrap()
    }

    fn t(s: &str) -> Ts {
        chrono::DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn targets_come_from_the_contract_else_the_priority() {
        let wo = doc(json!({"priority": "High", "reported_at": "2026-11-02T08:00:00.000Z"}));
        let f = sla_fields(&settings(), None, &wo, "UTC", t("2026-11-02T09:00:00Z"), None);
        assert_eq!(
            (f["response_due"].clone(), f["resolution_due"].clone(), f["sla_status"].clone()),
            (json!("2026-11-02T12:00:00.000Z"), json!("2026-11-03T08:00:00.000Z"), json!("On Track"))
        );
        let contract = doc(json!({"sla_response_hours": "2", "sla_resolution_hours": "0"}));
        let f = sla_fields(&settings(), Some(&contract), &wo, "UTC", t("2026-11-02T10:30:00Z"), None);
        assert_eq!((f["response_hours"].clone(), f["resolution_hours"].clone()), (json!("2"), json!("24")), "0 falls back to the priority");
        assert_eq!((f["response_breached"].clone(), f["sla_status"].clone()), (json!(true), json!("Breached")));
        let low = doc(json!({"priority": "Low", "reported_at": "2026-11-02T08:00:00.000Z"}));
        let none = sla_fields(&settings(), None, &low, "UTC", t("2026-11-09T09:00:00Z"), None);
        assert_eq!((none["sla_status"].clone(), none["response_breached"].clone()), (Value::Null, json!(false)), "no target, no verdict");
        // A planned visit's clock starts on its due day, in the workspace's zone.
        let planned = doc(json!({"priority": "High", "reported_at": "2026-10-20T08:00:00.000Z", "contract_due_date": "2026-11-02"}));
        let f = sla_fields(&settings(), None, &planned, "Asia/Kolkata", t("2026-11-01T00:00:00Z"), None);
        assert_eq!(f["sla_start"], json!("2026-11-01T18:30:00.000Z"));
        // Cancelling stops the clock.
        let cancelled = doc(json!({"priority": "High", "reported_at": "2026-11-02T08:00:00.000Z", "cancelled_at": "2026-11-02T09:00:00.000Z"}));
        assert_eq!(sla_fields(&settings(), None, &cancelled, "UTC", t("2026-11-05T00:00:00Z"), None)["sla_status"], json!("On Track"));
        assert_eq!(Decimal::from_str("4").unwrap(), settings().sla["High"].0);
    }

    /// Monday to Friday, 09:00 to 17:00 in London.
    fn office() -> Calendar {
        let day = vec![("09:00".to_string(), "17:00".to_string())];
        Calendar {
            name: "office".into(),
            zone: "Europe/London".into(),
            weekends: vec!["sat".into(), "sun".into()],
            holidays: Default::default(),
            revision: 1,
            hours: Some(["mon", "tue", "wed", "thu", "fri"].iter().map(|d| (d.to_string(), day.clone())).collect()),
            exceptions: Default::default(),
        }
    }

    #[test]
    fn plain_hours_are_as_before() {
        let wo = doc(json!({"priority": "High", "reported_at": "2026-11-02T08:00:00.000Z"}));
        let f = sla_fields(&settings(), None, &wo, "UTC", t("2026-11-02T09:00:00Z"), None);
        assert_eq!((f["response_due"].clone(), f["resolution_due"].clone()), (json!("2026-11-02T12:00:00.000Z"), json!("2026-11-03T08:00:00.000Z")));
        assert_eq!(f["sla_calendar"], Value::Null);
    }

    #[test]
    fn working_hours_skip_the_night_and_the_weekend() {
        // Friday 6 November 2026, 16:00 in London (GMT): one hour left that day, three on Monday.
        let wo = doc(json!({"priority": "High", "reported_at": "2026-11-06T16:00:00.000Z"}));
        let f = sla_fields(&settings(), None, &wo, "UTC", t("2026-11-06T16:30:00Z"), Some(&office()));
        assert_eq!((f["response_due"].clone(), f["sla_calendar"].clone()), (json!("2026-11-09T12:00:00.000Z"), json!("office")));
    }

    #[test]
    fn a_hold_moves_the_deadline_by_its_length() {
        let held = |to: Value| {
            doc(json!({"priority": "High", "reported_at": "2026-11-02T08:00:00.000Z", "on_hold": to.is_null(),
            "holds": [{"reason": "Waiting for Parts", "from_time": "2026-11-02T09:00:00.000Z", "to_time": to}]}))
        };
        let f = sla_fields(&settings(), None, &held(json!("2026-11-02T11:00:00.000Z")), "UTC", t("2026-11-02T11:30:00Z"), None);
        assert_eq!((f["response_due"].clone(), f["sla_status"].clone()), (json!("2026-11-02T14:00:00.000Z"), json!("On Track")));
        let open = sla_fields(&settings(), None, &held(Value::Null), "UTC", t("2026-11-02T10:00:00Z"), None);
        assert_eq!((open["response_due"].clone(), open["sla_status"].clone()), (json!("2026-11-02T13:00:00.000Z"), json!("Paused")));
    }

    #[test]
    fn a_breach_stays_a_breach_on_hold() {
        let wo = doc(json!({"priority": "High", "reported_at": "2026-11-02T08:00:00.000Z", "on_hold": true,
            "holds": [{"reason": "Other", "from_time": "2026-11-02T13:00:00.000Z"}]}));
        let f = sla_fields(&settings(), None, &wo, "UTC", t("2026-11-02T15:00:00Z"), None);
        assert_eq!((f["response_breached"].clone(), f["sla_status"].clone()), (json!(true), json!("Breached")));
    }

    #[test]
    fn a_held_arrival_is_judged_by_when_it_happened() {
        // Due at noon; the phone arrived at 11:00 and sent it at 14:00.
        let wo = doc(json!({"priority": "High", "reported_at": "2026-11-02T08:00:00.000Z", "arrived_at": "2026-11-02T11:00:00.000Z"}));
        let f = sla_fields(&settings(), None, &wo, "UTC", t("2026-11-02T14:00:00Z"), Some(&office()));
        assert_eq!(f["response_breached"], json!(false));
    }

    #[test]
    fn a_planned_visit_still_starts_on_its_day() {
        let planned = doc(json!({"priority": "High", "reported_at": "2026-10-20T08:00:00.000Z", "contract_due_date": "2026-11-02"}));
        let f = sla_fields(&settings(), None, &planned, "Asia/Kolkata", t("2026-11-01T00:00:00Z"), Some(&office()));
        assert_eq!(f["sla_start"], json!("2026-11-01T18:30:00.000Z"));
    }
}
