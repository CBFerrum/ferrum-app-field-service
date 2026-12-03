//! Payment on site through Payments (the `field_service_payments` package, N3): for a completed, invoiced work order the
//! technician makes one payment of what its invoice owes on the settings' account, and the customer pays by its link
//! (`take_payment`), or records cash on a manual account (`record_cash`; Payments asks its grant "Record Money Received").
//! The work order keeps the payment's id; each of Payments' events is claimed once and the payment READ (the event is a
//! hint, design S1 2.16): Paid only when Payments says Captured. A payment is replaced only after the old one ended.
//! Payments is asked through its operations (`uses`, `Kernel::call_tx`); there is no Rust dependency on it.

use crate::notify;
use async_trait::async_trait;
use ferrum_domain::util::{d, elevated, get, id, rows, s, sys};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::outbox::{self, Event};
use ferrum_kernel::{Ctx, Doc, DocHook, Error, EventSink, HookCtx, Kernel, Result, Tx};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::str::FromStr;
use uuid::Uuid;

pub(crate) const PACKAGE: &str = "field_service_payments";
const CREATE: &str = "payments.payment_intent.create";
const READ: &str = "payments.payment_intent.read";
const MARK_RECEIVED: &str = "payments.payment_intent.mark_received";
const ACCOUNT_READ: &str = "payments.payment_account.read";
/// A payment in these states may still take money: it is answered again, never replaced.
const LIVE: [&str; 4] = ["Open", "Awaiting Payer", "Processing", "Authorized"];
/// Who claims Payments' events here (`outbox::first_time`).
const CONSUMER: &str = "field_service.payments";
const PURPOSE: &str = "on-site";

async fn call(k: &Kernel, ctx: &Ctx, tx: &mut Tx, capability: &str, input: Value, key: Option<String>) -> Result<Value> {
    let mut inv = Invocation::new(capability, input);
    if let Some(key) = key {
        inv = inv.key(key);
    }
    Ok(k.call_tx(&notify::handle(k)?, ctx, tx, &inv).await?.result)
}

/// A payment or an account, read as the engine and only the one id this work order or the settings hold (a technician
/// holds no right in Payments).
async fn read(k: &Kernel, ctx: &Ctx, tx: &mut Tx, capability: &str, record: Uuid) -> Result<Value> {
    call(k, &elevated(ctx), tx, capability, json!({"id": record.to_string()}), None).await
}

fn decimal(v: Option<&Value>) -> Decimal {
    match v {
        Some(Value::String(t)) => Decimal::from_str(t.trim()).unwrap_or_default(),
        Some(Value::Number(n)) => Decimal::from_str(&n.to_string()).unwrap_or_default(),
        _ => Decimal::ZERO,
    }
}

fn status(p: &Value) -> &str {
    p.get("status").and_then(Value::as_str).unwrap_or_default()
}

/// What the work order says of a payment as Payments reads it now.
fn shown(p: &Value) -> &'static str {
    match status(p) {
        "Captured" if !p.get("late").and_then(Value::as_bool).unwrap_or(false) => "Paid",
        "Failed" => "Failed",
        "Voided" | "Expired" => "Expired",
        _ => "Awaiting Payment",
    }
}

/// The settings' on-site and cash accounts.
async fn accounts(k: &Kernel, ctx: &Ctx, tx: &mut Tx) -> Result<(Option<Uuid>, Option<Uuid>)> {
    let found = k.find_tx(&sys(ctx), tx, "FieldServiceSettings", &[], None, 1).await?;
    Ok(found.first().map_or((None, None), |d| (id(d, "fsp_payment_account"), id(d, "fsp_cash_account"))))
}

/// What the work order's invoice owes: (invoice, submitted, amount, customer, currency code).
async fn owed(k: &Kernel, ctx: &Ctx, tx: &mut Tx, wo: &Doc) -> Result<(Uuid, bool, Decimal, Value, String)> {
    let invoice = id(wo, "sales_invoice").ok_or_else(|| Error::invalid("the work order has no invoice yet"))?;
    let inv = get(k, &sys(ctx), tx, "SalesInvoice", invoice).await?;
    let submitted = inv.get("docstatus").and_then(Value::as_i64) == Some(1);
    let amount = if submitted { d(&inv, "outstanding_amount") } else { d(&inv, "grand_total") };
    if amount <= Decimal::ZERO {
        return Err(Error::invalid("nothing is owed on this work order"));
    }
    let code = match id(&inv, "currency") {
        Some(c) => s(&get(k, &sys(ctx), tx, "Currency", c).await?, "code").unwrap_or_default().to_string(),
        None => String::new(),
    };
    Ok((invoice, submitted, amount, inv.get("customer").cloned().unwrap_or(Value::Null), code))
}

/// The attempt a new payment of the work order is: the next one when the last ended, none while it is live. Captured
/// already: the work order says Paid and nothing is made.
async fn attempt(k: &Kernel, ctx: &Ctx, tx: &mut Tx, wo: &Doc, wo_id: Uuid) -> Result<std::result::Result<i64, Value>> {
    let Some(pi) = id(wo, "fsp_payment") else { return Ok(Ok(1)) };
    let p = read(k, ctx, tx, READ, pi).await?;
    if LIVE.contains(&status(&p)) {
        return Ok(Err(p));
    }
    if shown(&p) == "Paid" {
        let mut v = Doc::new();
        v.insert("fsp_payment_status".into(), json!("Paid"));
        k.set_values_tx(&sys(ctx), tx, "ServiceWorkOrder", wo_id, v).await?;
        return Err(Error::invalid("this work order is already paid"));
    }
    Ok(Ok(wo.get("fsp_attempt").and_then(Value::as_i64).unwrap_or(0) + 1))
}

/// `take_payment` and `record_cash` on a work order.
pub(crate) struct OnSite;

#[async_trait]
impl DocHook for OnSite {
    fn name(&self) -> &'static str {
        "field-service.on-site-payment"
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> Result<Option<Value>> {
        match name {
            "take_payment" => take_payment(hc, doc, params).await.map(Some),
            "record_cash" => record_cash(hc, doc, params).await.map(Some),
            _ => Ok(None),
        }
    }
}

async fn take_payment(hc: &mut HookCtx<'_>, doc: &Doc, params: &Value) -> Result<Value> {
    let wo_id = id(doc, "id").ok_or_else(|| Error::internal("work order without id"))?;
    let (k, sctx) = (hc.kernel, sys(hc.ctx));
    let wo = k.get_tx(&sctx, hc.tx, "ServiceWorkOrder", wo_id, true).await?;
    let account = accounts(k, hc.ctx, hc.tx).await?.0.ok_or_else(|| Error::invalid("set the on-site payment account in Field Service Settings"))?;
    let n = match attempt(k, hc.ctx, hc.tx, &wo, wo_id).await? {
        Ok(n) => n,
        // An open payment is answered again, never replaced (rule 4).
        Err(live) => {
            return Ok(json!({"payment": live.get("id"), "pay_url": live.get("pay_url"), "amount": live.get("amount"),
                             "expires_at": live.get("expires_at"), "sent": false}));
        }
    };
    let (invoice, submitted, amount, customer, code) = owed(k, hc.ctx, hc.tx, &wo).await?;
    let mut values = json!({"account": account.to_string(), "amount": amount.to_string(), "description": format!("Work order {}", s(&wo, "number").unwrap_or_default()),
                            "customer": customer, "source_entity": "ServiceWorkOrder", "source_id": wo_id.to_string(), "purpose": PURPOSE,
                            "payer_email": wo.get("contact_email"), "payer_name": wo.get("contact_name"), "link": true});
    // A draft invoice is refused by Payments: without it the payment is the customer's advance, applied when it is submitted.
    if submitted {
        values["invoice"] = json!(invoice.to_string());
    }
    let made = call(k, hc.ctx, hc.tx, CREATE, json!({"values": values}), Some(format!("on-site:{wo_id}:{n}"))).await?;
    let payment =
        made.get("id").and_then(Value::as_str).and_then(|v| v.parse::<Uuid>().ok()).ok_or_else(|| Error::internal("Payments made a payment without an id"))?;
    let mut v = Doc::new();
    v.insert("fsp_payment".into(), json!(payment.to_string()));
    v.insert("fsp_attempt".into(), json!(n));
    v.insert("fsp_payment_status".into(), json!("Awaiting Payment"));
    k.set_values_tx(&sctx, hc.tx, "ServiceWorkOrder", wo_id, v).await?;
    let pay_url = made.get("pay_url").cloned().unwrap_or(Value::Null);
    let sent = if params.get("send").is_some_and(|v| v.as_bool().unwrap_or(v.as_str() == Some("Yes"))) {
        let fresh = get(k, &sctx, hc.tx, "ServiceWorkOrder", wo_id).await?;
        let values = json!({"amount": format!("{} {code}", amount.normalize()).trim(), "pay_link": pay_url});
        crate::appointment::tell_customer(k, hc.ctx, hc.tx, &fresh, "field_service_payments.pay_link", values).await?
    } else {
        false
    };
    // The pay link is not kept on the work order, nor logged.
    Ok(json!({"payment": payment.to_string(), "pay_url": pay_url, "amount": amount.to_string(), "expires_at": made.get("expires_at"), "sent": sent}))
}

async fn record_cash(hc: &mut HookCtx<'_>, doc: &Doc, params: &Value) -> Result<Value> {
    let wo_id = id(doc, "id").ok_or_else(|| Error::internal("work order without id"))?;
    let (k, sctx) = (hc.kernel, sys(hc.ctx));
    let wo = k.get_tx(&sctx, hc.tx, "ServiceWorkOrder", wo_id, true).await?;
    let cash = accounts(k, hc.ctx, hc.tx).await?.1.ok_or_else(|| Error::invalid("set the cash account in Field Service Settings"))?;
    let account = read(k, hc.ctx, hc.tx, ACCOUNT_READ, cash).await?;
    if account.get("connection_id").and_then(Value::as_str).is_some_and(|c| !c.is_empty()) {
        return Err(Error::invalid("cash is recorded on a manual payment account"));
    }
    if account.get("disabled").and_then(Value::as_bool).unwrap_or(false) {
        return Err(Error::invalid("the cash account is disabled"));
    }
    let received = decimal(params.get("amount"));
    if received <= Decimal::ZERO {
        return Err(Error::field("amount", "must be more than zero"));
    }
    let reference =
        params.get("reference").and_then(Value::as_str).map(str::trim).filter(|r| !r.is_empty()).ok_or_else(|| Error::field("reference", "is required"))?;
    let (invoice, submitted, amount, customer, _) = owed(k, hc.ctx, hc.tx, &wo).await?;
    if received > amount {
        return Err(Error::field("amount", format!("more than the {} owed", amount.normalize())));
    }
    // A live pay link of the same work order makes Payments refuse the create (its unique key): returned as it is.
    let n = match attempt(k, hc.ctx, hc.tx, &wo, wo_id).await? {
        Ok(n) => n,
        Err(_) => wo.get("fsp_attempt").and_then(Value::as_i64).unwrap_or(0) + 1,
    };
    let mut values = json!({"account": cash.to_string(), "amount": received.to_string(), "description": format!("Work order {}", s(&wo, "number").unwrap_or_default()),
                            "customer": customer, "source_entity": "ServiceWorkOrder", "source_id": wo_id.to_string(), "purpose": PURPOSE});
    if submitted {
        values["invoice"] = json!(invoice.to_string());
    }
    let made = call(k, hc.ctx, hc.tx, CREATE, json!({"values": values}), Some(format!("cash:{wo_id}:{n}"))).await?;
    let payment =
        made.get("id").and_then(Value::as_str).and_then(|v| v.parse::<Uuid>().ok()).ok_or_else(|| Error::internal("Payments made a payment without an id"))?;
    // Payments' own refusal without the grant ("field-service holds no grant ...") rolls the whole action back, the payment with it.
    let input = json!({"id": payment.to_string(), "params": {"amount": received.to_string(), "reference": reference}});
    let got = call(k, hc.ctx, hc.tx, MARK_RECEIVED, input, Some(format!("cash-received:{wo_id}:{n}"))).await?;
    let state = if status(&got) == "Captured" { "Paid" } else { "Awaiting Payment" };
    let mut v = Doc::new();
    v.insert("fsp_payment".into(), json!(payment.to_string()));
    v.insert("fsp_attempt".into(), json!(n));
    v.insert("fsp_payment_status".into(), json!(state));
    k.set_values_tx(&sctx, hc.tx, "ServiceWorkOrder", wo_id, v).await?;
    Ok(json!({"payment": payment.to_string(), "status": got.get("status"), "captured_amount": got.get("captured_amount")}))
}

/// Payments' events about on-site payments: claimed once each, then the payment read and the work order told what it
/// says now (never by the event's own status: it is a hint).
pub(crate) struct PaymentEvents;

#[async_trait]
impl EventSink for PaymentEvents {
    fn name(&self) -> &'static str {
        "field_service_payments"
    }

    async fn on_event(&self, k: &Kernel, ev: &Event) -> Result<()> {
        let topic = ev.topic.strip_prefix("payments.").unwrap_or_default();
        if !matches!(topic, "intent_captured" | "intent_capture_reversed" | "intent_failed" | "intent_expired" | "intent_voided") {
            return Ok(());
        }
        let p = &ev.payload;
        if p.get("source_entity").and_then(Value::as_str) != Some("ServiceWorkOrder") || p.get("purpose").and_then(Value::as_str) != Some(PURPOSE) {
            return Ok(());
        }
        let uuid = |key: &str| p.get(key).and_then(Value::as_str).and_then(|v| v.parse::<Uuid>().ok());
        let (Some(wo_id), Some(intent)) = (uuid("source_id"), uuid("intent")) else { return Ok(()) };
        let schema = k.registry.schema(ev.tenant_id).await?;
        if !schema.packages.iter().any(|x| x == PACKAGE) {
            return Ok(());
        }
        let ctx = Ctx::system(ev.tenant_id, schema);
        let mut tx = k.db.tenant_tx(ev.tenant_id).await?;
        if !outbox::first_time(&mut tx, ev.tenant_id, CONSUMER, ev.id).await? {
            return Ok(());
        }
        let wo = match k.get_tx(&ctx, &mut tx, "ServiceWorkOrder", wo_id, true).await {
            Ok(w) => w,
            Err(Error::NotFound(_)) => {
                tx.commit().await?;
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        // Another payment of this work order (an earlier attempt) moves nothing.
        if id(&wo, "fsp_payment") != Some(intent) {
            tx.commit().await?;
            return Ok(());
        }
        let now = shown(&read(k, &ctx, &mut tx, READ, intent).await?);
        let was = s(&wo, "fsp_payment_status").unwrap_or_default().to_string();
        let mut v = Doc::new();
        v.insert("fsp_payment_status".into(), json!(now));
        k.set_values_tx(&ctx, &mut tx, "ServiceWorkOrder", wo_id, v).await?;
        if now == "Paid" && was != "Paid" {
            let title = format!("{} was paid", s(&wo, "number").unwrap_or_default());
            let crew: Vec<String> = rows(&wo, "crew").iter().filter_map(|r| s(r, "user_email").map(str::to_string)).collect();
            notify::emails(&mut tx, ev.tenant_id, &crew, &title, "ServiceWorkOrder", wo_id).await?;
            if let Some(creator) = id(&wo, "created_by") {
                notify::user(&mut tx, ev.tenant_id, creator, &title, "ServiceWorkOrder", wo_id).await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_work_order_says_what_the_payment_reads() {
        assert_eq!(shown(&json!({"status": "Captured", "late": false})), "Paid");
        assert_eq!(shown(&json!({"status": "Captured", "late": true})), "Awaiting Payment", "money that came after the page closed is not this job's yet");
        assert_eq!(shown(&json!({"status": "Failed"})), "Failed");
        assert_eq!(shown(&json!({"status": "Expired"})), "Expired");
        assert_eq!(shown(&json!({"status": "Voided"})), "Expired");
        for st in ["Open", "Awaiting Payer", "Processing", "Authorized"] {
            assert_eq!(shown(&json!({"status": st})), "Awaiting Payment", "{st}");
        }
    }
}
