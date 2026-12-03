//! Inspections through Forms (the `field_service_forms` package, S11-C7a): a checklist template names a published form of
//! Forms; a work order with that template carries it, and its technician opens the form by a link made once per work order
//! and form (`forms.form.send_survey`, delivery Link, key `inspection:{work_order}:{form}`). When it is answered, Forms'
//! `forms.survey_answered` event tells which response; its answers (`forms.form_response.read`, nothing else of it) are
//! kept on the work order as its readings, the latest revision only. Forms is asked through its operations (`uses`,
//! `Kernel::call_tx`); there is no Rust dependency on it, and without the connector a work order completes as before.

use crate::{linked, notify, stored};
use async_trait::async_trait;
use chrono::Utc;
use ferrum_domain::util::{id, s, set, sys};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::outbox::{self, Event};
use ferrum_kernel::{Ctx, Doc, DocHook, Error, EventSink, HookCtx, Kernel, Result};
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) const PACKAGE: &str = "field_service_forms";
const SEND: &str = "forms.form.send_survey";
const READ: &str = "forms.form_response.read";
const ANSWERED: &str = "forms.survey_answered";

/// The inspection form on a work order: taken from its checklist template, fixed once opened, answered before completion
/// where the settings ask for it, and opened by link (`open_inspection`).
pub(crate) struct Inspect;

#[async_trait]
impl DocHook for Inspect {
    fn name(&self) -> &'static str {
        "field-service.inspect"
    }

    fn fills(&self) -> &'static [&'static str] {
        &["fsf_form"]
    }

    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        let old = stored(hc, doc).await?;
        let chosen = old.as_ref().is_none_or(|o| o.get("checklist_template") != doc.get("checklist_template"));
        if !chosen || s(doc, "fsf_form").is_some() {
            return Ok(());
        }
        let Some(template) = id(doc, "checklist_template") else { return Ok(()) };
        if let Some(t) = linked(hc.kernel, &sys(hc.ctx), hc.tx, "ServiceChecklistTemplate", template).await?
            && let Some(form) = s(&t, "fsf_form")
        {
            set(doc, "fsf_form", form);
        }
        Ok(())
    }

    async fn validate(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if let Some(old) = stored(hc, doc).await?
            && s(&old, "fsf_invitation").is_some()
            && old.get("fsf_form") != doc.get("fsf_form")
        {
            return Err(Error::field("fsf_form", "the inspection was already opened with its form: it cannot change"));
        }
        Ok(())
    }

    async fn before_submit(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        if s(doc, "fsf_form").is_none() || s(doc, "fsf_response").is_some() {
            return Ok(());
        }
        let settings = hc.kernel.find_tx(&sys(hc.ctx), hc.tx, "FieldServiceSettings", &[], None, 1).await?;
        if settings.first().is_some_and(|d| ferrum_domain::util::b(d, "fsf_require_inspection")) {
            return Err(Error::field("fsf_response", "the inspection form must be answered before the work order is completed"));
        }
        Ok(())
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, _params: &Value) -> Result<Option<Value>> {
        if name != "open_inspection" {
            return Ok(None);
        }
        let wo_id = id(doc, "id").ok_or_else(|| Error::internal("work order without id"))?;
        let sctx = sys(hc.ctx);
        // Locked: two presses at once make one link.
        let wo = hc.kernel.get_tx(&sctx, hc.tx, "ServiceWorkOrder", wo_id, true).await?;
        if let Some(link) = s(&wo, "fsf_link").filter(|l| !l.is_empty()) {
            return Ok(Some(json!({"link": link, "opened": false})));
        }
        let form = id(&wo, "fsf_form").ok_or_else(|| Error::field("fsf_form", "name the inspection form first"))?;
        let key = format!("inspection:{wo_id}:{form}");
        let params = json!({"event_key": key, "recipient_user": hc.ctx.user.to_string(), "subject_entity": "ServiceWorkOrder",
                            "subject_id": wo_id.to_string(), "delivery": "Link"});
        let ask = Invocation::new(SEND, json!({"id": form.to_string(), "params": params})).key(key);
        let answer = hc.kernel.call_tx(&notify::handle(hc.kernel)?, &sctx, hc.tx, &ask).await.map_err(absent)?.result;
        let link = answer.get("link").and_then(Value::as_str).filter(|l| !l.is_empty());
        let invitation = answer.get("invitation").and_then(Value::as_str).filter(|i| !i.is_empty());
        let (Some(link), Some(invitation)) = (link, invitation) else {
            return Err(Error::invalid("Forms did not give an inspection link: the form may not be published, or it asked this person lately"));
        };
        let mut v = Doc::new();
        v.insert("fsf_invitation".into(), json!(invitation));
        v.insert("fsf_link".into(), json!(link));
        hc.kernel.set_values_tx(&sctx, hc.tx, "ServiceWorkOrder", wo_id, v).await?;
        Ok(Some(json!({"link": link, "opened": true})))
    }
}

/// Forms not installed (or older than this connector was built for) says so in the feature's words; any other refusal is
/// Forms' own, unchanged.
fn absent(e: Error) -> Error {
    if e.code() == "capability_unavailable" {
        Error::invalid(format!("opening the inspection needs Forms' {SEND}, which is not installed here: {e}"))
    } else {
        e
    }
}

/// An answered inspection's readings onto its work order: the response the work order's own invitation was answered
/// with, once per event, a newer revision over an older.
pub(crate) struct Readings;

#[async_trait]
impl EventSink for Readings {
    fn name(&self) -> &'static str {
        "field_service_readings"
    }

    async fn on_event(&self, k: &Kernel, ev: &Event) -> Result<()> {
        if ev.topic != ANSWERED || ev.payload["subject_entity"] != "ServiceWorkOrder" {
            return Ok(());
        }
        let uuid = |key: &str| ev.payload.get(key).and_then(Value::as_str).and_then(|v| v.parse::<Uuid>().ok());
        let (Some(wo_id), Some(invitation), Some(response), Some(revision)) =
            (uuid("subject_id"), uuid("invitation"), uuid("response"), ev.payload.get("revision").and_then(Value::as_i64))
        else {
            return Ok(());
        };
        let schema = k.registry.schema(ev.tenant_id).await?;
        // The connector is not installed in this workspace.
        if schema.entity("ServiceWorkOrder").is_none_or(|e| e.field("fsf_readings").is_none()) {
            return Ok(());
        }
        let ctx = Ctx::system(ev.tenant_id, schema);
        let mut tx = k.db.tenant_tx(ev.tenant_id).await?;
        if !outbox::first_time(&mut tx, ev.tenant_id, "field_service.survey", ev.id).await? {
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
        // An invitation this work order does not wait on, or a revision it already holds, moves nothing.
        let held = wo.get("fsf_revision").and_then(Value::as_i64).unwrap_or(0);
        if id(&wo, "fsf_invitation") != Some(invitation) || held >= revision {
            tx.commit().await?;
            return Ok(());
        }
        let read = Invocation::new(READ, json!({"id": response.to_string()}));
        let answer = k.call_tx(&notify::handle(k)?, &ctx, &mut tx, &read).await?.result;
        let answers = answer.get("answers").filter(|a| a.is_object()).cloned().unwrap_or_else(|| json!({}));
        let mut v = Doc::new();
        v.insert("fsf_response".into(), json!(response.to_string()));
        v.insert("fsf_readings".into(), answers);
        v.insert("fsf_revision".into(), json!(revision));
        v.insert("fsf_inspected_at".into(), crate::ts_value(Utc::now()));
        k.set_values_tx(&ctx, &mut tx, "ServiceWorkOrder", wo_id, v).await?;
        tx.commit().await?;
        Ok(())
    }
}
