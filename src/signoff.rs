//! The customer's sign-off through Sign (the `field_service_sign` package, S11-C7b): on site, the technician makes the work
//! report (`field_service.work_report`, a PDF) and asks Sign for a request about the work order with one signer who signs
//! In Person on the technician's device (`sign.sign_request.create`, as the technician: In Person runs as the host, never
//! as the system), once per attempt. When Sign has sent it, `sign_off_link` opens the signing page for 15 minutes, the
//! host saying they checked who signs. What Sign says when the request ends (`sign.request_*`) is heard by `SignEvents`:
//! signed, the sealed PDF is copied onto the work order and stands for the drawn signature; declined, expired, voided or
//! failed, the work order says so and a new sign-off may start. Only the request the work order waits on is heard, once.

use crate::notify;
use async_trait::async_trait;
use chrono::Utc;
use ferrum_domain::util::{elevated, id, s, sys};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::documents::{Generate, generate};
use ferrum_kernel::outbox::Event;
use ferrum_kernel::{Ctx, Doc, DocHook, Error, EventSink, HookCtx, Kernel, Result};
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) const PACKAGE: &str = "field_service_sign";
const CREATE: &str = "sign.sign_request.create";
const READ: &str = "sign.sign_request.read";
const LINK: &str = "sign.sign_request.signing_link";
const VOID: &str = "sign.sign_request.void";
/// What the work order says while the request is out.
const OUT: &str = "Out for Signature";

fn hosted_only(ctx: &Ctx) -> Result<()> {
    if ctx.is_system || ctx.email.is_empty() {
        return Err(Error::Forbidden("a customer signs in person with a signed-in person hosting: the system cannot".into()));
    }
    Ok(())
}

fn text(params: &Value, key: &str) -> Option<String> {
    params.get(key).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty()).map(str::to_string)
}

fn yes(params: &Value, key: &str) -> bool {
    params.get(key).is_some_and(|v| v.as_bool().unwrap_or(matches!(v.as_str(), Some("Yes" | "true" | "1"))))
}

/// `sign_off`, `sign_off_link` and `withdraw_sign_off` on a work order.
pub(crate) struct SignOff;

#[async_trait]
impl DocHook for SignOff {
    fn name(&self) -> &'static str {
        "field-service.sign-off"
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> Result<Option<Value>> {
        let wo_id = id(doc, "id").ok_or_else(|| Error::internal("work order without id"))?;
        match name {
            "sign_off" => sign_off(hc, wo_id, params).await.map(Some),
            "sign_off_link" => {
                if !yes(params, "checked_identity") {
                    return Err(Error::field("checked_identity", "say that you checked who is signing"));
                }
                hosted_only(hc.ctx)?;
                let request = id(doc, "fss_request").ok_or_else(|| Error::invalid("no sign-off is out"))?;
                // Its state, read as the engine and only for this one request (the technician holds no right in Sign).
                let read = Invocation::new(READ, json!({"id": request.to_string()}));
                let found = hc.kernel.call_tx(&notify::handle(hc.kernel)?, &elevated(hc.ctx), hc.tx, &read).await?.result;
                if !matches!(found.get("status").and_then(Value::as_str), Some("Sent" | "In Progress")) {
                    // Sign sends within the minute; the screen asks again.
                    return Ok(Some(json!({"ready": false, "url": null, "expires_at": null})));
                }
                let params = json!({"signer": "Customer", "minutes": 15, "checked_identity": true});
                let link = Invocation::new(LINK, json!({"id": request.to_string(), "params": params}))
                    .key(format!("signoff-link:{request}:{}", Utc::now().timestamp() / 60));
                // As the host: In Person names the person at the screen. The URL is never logged and never kept here.
                let opened = hc.kernel.call_tx(&notify::handle(hc.kernel)?, hc.ctx, hc.tx, &link).await?.result;
                Ok(Some(json!({"ready": true, "url": opened.get("url"), "expires_at": opened.get("expires_at")})))
            }
            "withdraw_sign_off" => {
                let request = id(doc, "fss_request").ok_or_else(|| Error::invalid("no sign-off is out"))?;
                let void = Invocation::new(VOID, json!({"id": request.to_string(), "params": {"reason": "Withdrawn on the work order"}}))
                    .key(format!("signoff-void:{request}"));
                hc.kernel.call_tx(&notify::handle(hc.kernel)?, hc.ctx, hc.tx, &void).await?;
                // Sign's event sets Voided.
                Ok(Some(json!({"sign_off": OUT})))
            }
            _ => Ok(None),
        }
    }
}

async fn sign_off(hc: &mut HookCtx<'_>, wo_id: Uuid, params: &Value) -> Result<Value> {
    hosted_only(hc.ctx)?;
    // Sign signs PDFs, and the file made here cannot be read back until this commits: checked now what it will be.
    if !hc.kernel.pdf_enabled() {
        return Err(Error::invalid("Sign signs PDFs, and this server has no PDF service (FERRUM_PDF_URL): set it up, or take the drawn signature"));
    }
    let signer = text(params, "signer_name").ok_or_else(|| Error::field("signer_name", "say who signs"))?;
    let sctx = sys(hc.ctx);
    // Locked, and checked again: two presses make one request.
    let wo = hc.kernel.get_tx(&sctx, hc.tx, "ServiceWorkOrder", wo_id, true).await?;
    if matches!(s(&wo, "fss_status"), Some(OUT | "Signed")) {
        return Err(Error::Conflict("a sign-off is already out".into()));
    }
    let number = s(&wo, "number").unwrap_or_default().to_string();
    let made = generate(
        hc.kernel,
        hc.tx,
        &elevated(hc.ctx),
        &Generate { template: "field_service.work_report".into(), record: wo_id, name: Some(format!("Work report {number}")), ..Default::default() },
    )
    .await?;
    let email = text(params, "signer_email").or_else(|| s(&wo, "contact_email").map(str::to_string));
    let values = json!({
        "title": format!("Work report {number}"),
        "message": format!("Please sign the work report {number}"),
        "document": made.url,
        "source_sha256": made.sha256,
        "signers": [{"role": "Customer", "name": signer, "email": email, "signing_order": 1, "delivery": "In Person", "verify_identity": "None"}],
        "reference_entity": "ServiceWorkOrder",
        "reference_id": wo_id.to_string(),
        "send_on_create": true,
        "verify_identity": "None",
    });
    // One request per attempt: a new one names the one before it.
    let key = format!("signoff:{wo_id}:{}", s(&wo, "fss_request").unwrap_or("first"));
    let ask = Invocation::new(CREATE, json!({"values": values})).key(key);
    // As the person: In Person runs as the host.
    let made = hc.kernel.call_tx(&notify::handle(hc.kernel)?, hc.ctx, hc.tx, &ask).await?.result;
    let request =
        made.get("id").and_then(Value::as_str).and_then(|v| v.parse::<Uuid>().ok()).ok_or_else(|| Error::internal("Sign made a request without an id"))?;
    let mut v = Doc::new();
    v.insert("fss_request".into(), json!(request.to_string()));
    v.insert("fss_status".into(), json!(OUT));
    v.insert("fss_signer".into(), json!(signer));
    v.insert("fss_note".into(), Value::Null);
    v.insert("fss_signed_document".into(), Value::Null);
    hc.kernel.set_values_tx(&sctx, hc.tx, "ServiceWorkOrder", wo_id, v).await?;
    Ok(json!({"sign_request": request.to_string(), "sign_off": OUT}))
}

/// Hears Sign's events about a request made for a work order.
pub(crate) struct SignEvents;

#[async_trait]
impl EventSink for SignEvents {
    fn name(&self) -> &'static str {
        "field_service_sign"
    }

    async fn on_event(&self, k: &Kernel, ev: &Event) -> Result<()> {
        let (state, said) = match ev.topic.as_str() {
            "sign.request_completed" => ("Signed", None),
            "sign.request_declined" => ("Declined", Some("The customer declined to sign")),
            "sign.request_expired" => ("Expired", Some("The request expired before the customer signed")),
            "sign.request_voided" => ("Voided", Some("The request was voided")),
            "sign.request_failed" => ("Failed", Some("The request could not be sent")),
            _ => return Ok(()),
        };
        if ev.payload["reference_entity"] != "ServiceWorkOrder" {
            return Ok(());
        }
        let (Some(request), Some(wo_id)) = (ev.record_id, ev.payload["reference_id"].as_str().and_then(|v| v.parse::<Uuid>().ok())) else {
            return Ok(());
        };
        let schema = k.registry.schema(ev.tenant_id).await?;
        if schema.entity("ServiceWorkOrder").is_none_or(|e| e.field("fss_status").is_none()) {
            return Ok(());
        }
        let ctx = Ctx::system(ev.tenant_id, schema);
        let mut tx = k.db.tenant_tx(ev.tenant_id).await?;
        let wo = match k.get_tx(&ctx, &mut tx, "ServiceWorkOrder", wo_id, true).await {
            Ok(w) => w,
            Err(Error::NotFound(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        // Only the request this work order waits on, and once: a repeat, or an earlier request's end, finds it moved on.
        if s(&wo, "fss_request") != Some(request.to_string().as_str()) || s(&wo, "fss_status") != Some(OUT) {
            return Ok(());
        }
        let mut v = Doc::new();
        v.insert("fss_status".into(), json!(state));
        if let Some(said) = said {
            let why = ev.payload["reason"].as_str().filter(|r| !r.is_empty());
            v.insert("fss_note".into(), json!(why.map_or_else(|| said.to_string(), |why| format!("{said}: {why}"))));
        }
        if state == "Signed" {
            // A copy of the sealed PDF of the work order's own, which whoever reads the work order may open.
            let sealed = ev.payload["sealed_document"].as_str().and_then(|u| u.rsplit('/').next()).and_then(|f| f.parse::<Uuid>().ok());
            if let Some(file) = sealed {
                let copy = k.copy_file(&ctx, file, Some(("ServiceWorkOrder", wo_id))).await?;
                v.insert("fss_signed_document".into(), copy.get("url").cloned().unwrap_or(Value::Null));
            }
            // It stands for the drawn signature while the work order is still a draft.
            if wo.get("docstatus").and_then(Value::as_i64).unwrap_or(0) == 0 {
                v.insert("signed_by".into(), wo.get("fss_signer").cloned().unwrap_or(Value::Null));
                v.insert("signed_at".into(), crate::ts_value(Utc::now()));
            }
        }
        k.set_values_tx(&ctx, &mut tx, "ServiceWorkOrder", wo_id, v).await?;
        tx.commit().await?;
        Ok(())
    }
}
