//! A job's inspection through Forms (S11-C7a, `FERRUM_FIELD_SERVICE_TEST_DATABASE_URL`, emptied first; each test its own
//! workspace), with the real Forms app beside this one: the checklist template names a published form, the technician
//! opens it from the work order by one link, and its answers come back onto the work order as readings, once per event,
//! the latest revision only. Without the connector a work order completes as before.

mod common;
use common::*;
use ferrum_kernel::{Ctx, KernelSettings, SiteRequest};
use serde_json::{Map, Value, json};
use tokio::sync::OnceCell;
use uuid::Uuid;

static KIT: OnceCell<Kit> = OnceCell::const_new();

/// Field Service with its connector with Forms.
fn with_forms() -> std::result::Result<Vec<ferrum_meta::Package>, ferrum_meta::MetaError> {
    with(&["field_service_forms"])
}

/// Forms' own package (its connectors with Payments and Sign need apps not booted here).
fn forms_only() -> std::result::Result<Vec<ferrum_meta::Package>, ferrum_meta::MetaError> {
    Ok(ferrum_app_forms::packages()?.into_iter().filter(|p| p.name() == "forms").collect())
}

async fn kit() -> &'static Kit {
    KIT.get_or_init(|| async {
        let apps = [
            app!("erp", ferrum_app_erp),
            App { id: "forms", packages: forms_only, register: ferrum_app_forms::register, reports: ferrum_app_forms::reports },
            App { id: "field-service", packages: with_forms, register: ferrum_app_field_service::register, reports: ferrum_app_field_service::reports },
        ];
        let settings = KernelSettings { public_url: Some("https://ferrum.example.test".into()), ..Default::default() };
        Kit::boot_with(&database("FERRUM_FIELD_SERVICE_TEST_DATABASE_URL"), &apps, Vec::new(), settings).await
    })
    .await
}

const PACKAGES: [&str; 3] = ["field_service", "forms", "field_service_forms"];

struct World {
    shop: Shop,
    form: Uuid,
    slug: String,
    template: Uuid,
}

/// The firm with Forms, a published inspection form (`pressure` a number, `condition` a choice) and a checklist template
/// naming it.
async fn world(slug: &str) -> World {
    let shop = Shop::open_in(kit().await, &PACKAGES, slug).await;
    let form = shop
        .insert(
            &shop.admin,
            "Form",
            json!({"title": "Boiler inspection", "kind": "Form", "min_fill_seconds": 0, "survey_cooldown_days": 0,
                   "questions": [{"key": "pressure", "label": "Pressure (bar)", "question_type": "number"},
                                 {"key": "condition", "label": "Condition", "question_type": "select", "options": ["Good", "Worn", "Failed"]}]}),
        )
        .await;
    let form_id = uid(&form);
    shop.act(&shop.admin, "Form", form_id, "publish", json!({})).await;
    let slug_of = shop.get("Form", form_id).await["slug"].as_str().expect("a slug").to_string();
    let template = uid(&shop
        .insert(
            &shop.admin,
            "ServiceChecklistTemplate",
            json!({"template_name": "Boiler service", "items": [{"task": "Check the flue", "required": false}], "fsf_form": form_id.to_string()}),
        )
        .await);
    World { shop, form: form_id, slug: slug_of, template }
}

impl World {
    /// A work order with the inspection's template, Alice on site.
    async fn job(&self) -> Uuid {
        let wo = self.shop.job(json!({"checklist_template": self.template.to_string()})).await;
        self.shop.on_site(wo, 9).await;
        wo
    }

    async fn open(&self, who: &Ctx, wo: Uuid) -> ferrum_kernel::Result<Value> {
        self.shop.try_act(who, "ServiceWorkOrder", wo, "open_inspection", json!({})).await
    }

    /// Forms' public page, as a browser calls it.
    async fn page(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let query: Map<String, Value> = query.split('&').filter_map(|p| p.split_once('=')).map(|(k, v)| (k.to_string(), json!(v))).collect();
        let req = SiteRequest {
            tenant: self.shop.ws.tenant,
            user: None,
            method: method.into(),
            path: path.into(),
            query,
            headers: Map::new(),
            body: body.map(|b| b.to_string().into_bytes()).unwrap_or_default(),
            client_ip: "203.0.113.7".into(),
        };
        let r = self.shop.k.hooks.site("forms").expect("Forms' site").handle(&self.shop.k, req).await.expect("Forms answers");
        (r.status, serde_json::from_slice(&r.body).unwrap_or(Value::Null))
    }

    /// The customer's answers sent through the invitation's link, as Forms' own `an_invitation_answers_once` does; then
    /// Forms' event delivered. The response's id.
    async fn answer(&self, link: &str, answers: Value) -> Uuid {
        let token = link.split("?i=").nth(1).expect("an invitation link").to_string();
        let (status, opened) = self.page("GET", &format!("/f/{}?i={token}", self.slug), None).await;
        assert_eq!(status, 200, "{opened}");
        let session = opened["token"].as_str().expect("a session").to_string();
        let (status, receipt) =
            self.page("POST", &format!("/f/{}/responses", self.slug), Some(json!({"token": session, "invitation": token, "answers": answers}))).await;
        assert_eq!(status, 201, "{receipt}");
        let resp = self.shop.list(&self.shop.admin, "FormResponse", json!({"number": receipt["number"]})).await;
        self.deliver().await;
        uid(&resp[0])
    }

    async fn deliver(&self) {
        for _ in 0..20 {
            if self.shop.k.dispatch_outbox_once().await.expect("dispatch") == 0 {
                break;
            }
        }
    }

    /// Forms' event about a work order, as Forms says it: ids and the revision, never an answer. Its outbox id.
    async fn told(&self, wo: Uuid, invitation: &Value, response: Uuid, revision: i64) -> i64 {
        let mut tx = self.shop.k.db.tenant_tx(self.shop.ws.tenant).await.unwrap();
        let payload = json!({"form": self.form.to_string(), "invitation": invitation, "response": response.to_string(), "revision": revision,
                             "subject_entity": "ServiceWorkOrder", "subject_id": wo.to_string(), "event_key": format!("inspection:{wo}:{}", self.form),
                             "metric": null, "metric_score": null});
        ferrum_kernel::outbox::enqueue(&mut tx, self.shop.ws.tenant, "forms.survey_answered", Some("FormResponse"), Some(response), payload).await.unwrap();
        tx.commit().await.unwrap();
        let id = self.shop.count("select max(id) from outbox where tenant_id = $1 and topic = 'forms.survey_answered' and record_id = $2", response).await;
        self.deliver().await;
        id
    }

    async fn invitations(&self) -> i64 {
        self.shop.count("select count(*) from e_form_invitation where tenant_id = $1 and form = $2", self.form).await
    }
}

#[test]
fn a_work_order_opens_its_inspection_form_by_link() {
    run(async {
        let w = world("insp1").await;
        let wo = w.job().await;
        assert_eq!(w.shop.get("ServiceWorkOrder", wo).await["fsf_form"], json!(w.form.to_string()), "taken from the checklist template");
        let opened = w.open(&w.shop.alice_u, wo).await.expect("the technician opens it on site");
        assert_eq!(opened["opened"], json!(true));
        assert!(opened["link"].as_str().is_some_and(|l| l.contains("?i=")), "{opened}");
        assert_eq!(w.invitations().await, 1);
        assert_eq!(
            w.shop.count("select count(*) from e_form_invitation where tenant_id = $1 and form = $2 and subject_entity = 'ServiceWorkOrder'", w.form).await,
            1
        );
        assert_eq!(
            w.shop.count("select count(*) from message_send where tenant_id = $1 and record_id = $2 and template like 'forms.%'", wo).await,
            0,
            "nothing mailed"
        );
    });
}

#[test]
fn opening_twice_gives_the_same_link() {
    run(async {
        let w = world("insp2").await;
        let wo = w.job().await;
        let first = w.open(&w.shop.alice_u, wo).await.expect("opened");
        // Another press (another key): the stored link is answered and Forms is not asked again.
        let again = w.open(&w.shop.alice_u, wo).await.expect("again");
        assert_eq!((again["link"].clone(), again["opened"].clone()), (first["link"].clone(), json!(false)));
        assert_eq!(w.invitations().await, 1);
    });
}

#[test]
fn readings_come_back_onto_the_work_order() {
    run(async {
        let w = world("insp3").await;
        let wo = w.job().await;
        let link = w.open(&w.shop.alice_u, wo).await.expect("opened")["link"].as_str().unwrap().to_string();
        let response = w.answer(&link, json!({"pressure": 4.2, "condition": "Worn"})).await;
        let d = w.shop.get("ServiceWorkOrder", wo).await;
        let kept = w.shop.get("FormResponse", response).await["answers"].clone();
        assert_eq!(d["fsf_readings"], kept, "the answers as Forms normalised them");
        assert_eq!((kept["condition"].clone(), kept.as_object().map(|o| o.len())), (json!("Worn"), Some(2)));
        assert_eq!(d["fsf_response"], json!(response.to_string()));
        assert!(d["fsf_inspected_at"].is_string());
        assert_eq!(d["fsf_revision"], json!(1));
    });
}

#[test]
fn an_answer_for_another_invitation_changes_nothing() {
    run(async {
        let w = world("insp4").await;
        let wo = w.job().await;
        w.open(&w.shop.alice_u, wo).await.expect("opened");
        let other = json!(Uuid::now_v7().to_string());
        w.told(wo, &other, Uuid::now_v7(), 1).await;
        let d = w.shop.get("ServiceWorkOrder", wo).await;
        assert!(d["fsf_response"].is_null() && d["fsf_readings"].is_null(), "an invitation the work order does not wait on: {d:?}");
    });
}

#[test]
fn an_older_revision_does_not_replace_a_newer() {
    run(async {
        let w = world("insp5").await;
        let wo = w.job().await;
        let link = w.open(&w.shop.alice_u, wo).await.expect("opened")["link"].as_str().unwrap().to_string();
        let response = w.answer(&link, json!({"pressure": 3.9, "condition": "Good"})).await;
        let invitation = w.shop.get("ServiceWorkOrder", wo).await["fsf_invitation"].clone();
        w.told(wo, &invitation, response, 3).await;
        let newer = w.shop.get("ServiceWorkOrder", wo).await;
        assert_eq!(newer["fsf_revision"], json!(3));
        w.told(wo, &invitation, response, 2).await;
        let d = w.shop.get("ServiceWorkOrder", wo).await;
        assert_eq!(
            (d["fsf_revision"].clone(), d["fsf_inspected_at"].clone()),
            (json!(3), newer["fsf_inspected_at"].clone()),
            "revision 2 after 3 changes nothing"
        );
    });
}

#[test]
fn the_same_event_twice_is_read_once() {
    run(async {
        let w = world("insp6").await;
        let wo = w.job().await;
        let link = w.open(&w.shop.alice_u, wo).await.expect("opened")["link"].as_str().unwrap().to_string();
        let response = w.answer(&link, json!({"pressure": 4.0, "condition": "Good"})).await;
        let invitation = w.shop.get("ServiceWorkOrder", wo).await["fsf_invitation"].clone();
        let event = w.told(wo, &invitation, response, 2).await;
        let once = w.shop.get("ServiceWorkOrder", wo).await;
        // The same event delivered again.
        let mut tx = w.shop.k.db.tenant_tx(w.shop.ws.tenant).await.unwrap();
        sqlx::query("update outbox set processed_at = null, attempts = 0, available_at = now() where tenant_id = $1 and id = $2")
            .bind(w.shop.ws.tenant)
            .bind(event)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        w.deliver().await;
        let mut tx = w.shop.k.db.tenant_tx(w.shop.ws.tenant).await.unwrap();
        let (claimed, duplicates): (bool, i32) =
            sqlx::query_as("select claimed, duplicates from event_receipt where tenant_id = $1 and consumer = 'field_service.survey' and event_id = $2")
                .bind(w.shop.ws.tenant)
                .bind(event)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        tx.commit().await.unwrap();
        assert_eq!((claimed, duplicates), (true, 1), "one claim and one duplicate");
        assert_eq!(w.shop.get("ServiceWorkOrder", wo).await["fsf_inspected_at"], once["fsf_inspected_at"], "read once");
    });
}

#[test]
fn completion_waits_for_the_inspection_when_required() {
    run(async {
        let w = world("insp7").await;
        w.shop.update(&w.shop.admin, "FieldServiceSettings", w.shop.settings, json!({"fsf_require_inspection": true})).await;
        let wo = w.job().await;
        let early = w.shop.try_act(&w.shop.alice_u, "ServiceWorkOrder", wo, "complete", json!({})).await;
        refused(early, "invalid", "fsf_response: the inspection form must be answered before the work order is completed");
        let link = w.open(&w.shop.alice_u, wo).await.expect("opened")["link"].as_str().unwrap().to_string();
        w.answer(&link, json!({"pressure": 4.1, "condition": "Good"})).await;
        let done = w.shop.act(&w.shop.alice_u, "ServiceWorkOrder", wo, "complete", json!({})).await;
        assert_eq!(done["status"], json!("Completed"));
    });
}

#[test]
fn the_form_cannot_change_once_opened() {
    run(async {
        let w = world("insp8").await;
        let wo = w.job().await;
        w.open(&w.shop.alice_u, wo).await.expect("opened");
        let other = uid(&w
            .shop
            .insert(&w.shop.admin, "Form", json!({"title": "Other", "kind": "Form", "questions": [{"key": "a", "label": "A", "question_type": "short_text"}]}))
            .await);
        let changed = w.shop.try_update(&w.shop.dispatcher, "ServiceWorkOrder", wo, json!({"fsf_form": other.to_string()})).await;
        refused(changed, "invalid", "fsf_form: the inspection was already opened with its form: it cannot change");
    });
}

#[test]
fn without_forms_a_work_order_completes_as_before() {
    run(async {
        let shop = Shop::open_in(kit().await, &["field_service"], "insp9").await;
        let wo = shop.job(json!({})).await;
        let entity = shop.admin.schema.entity("ServiceWorkOrder").unwrap();
        assert!(entity.field("fsf_form").is_none(), "no connector field");
        assert!(!entity.def.actions.iter().any(|a| a.name == "open_inspection"), "the action is not offered");
        shop.on_site(wo, 9).await;
        assert_eq!(shop.act(&shop.alice_u, "ServiceWorkOrder", wo, "complete", json!({})).await["status"], json!("Completed"));
    });
}
