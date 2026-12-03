//! Field Service tells its customers through the platform's messages (S2-FS1): the package's templates, in the wording a
//! workspace edits, by e-mail and, where a number was given for the job and the workspace has a text channel (here the
//! Telecom app's simulator), by text; a reminder before the visit, once and again after a move; a note when the work is
//! done. `FERRUM_FIELD_SERVICE_TEST_DATABASE_URL`, emptied first; each test its own workspace.

mod common;
use chrono::{Duration, Utc};
use common::*;
use ferrum_kernel::{Ctx, Kernel, SiteRequest};
use ferrum_meta::MessageDef;
use serde_json::{Map, json};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::OnceCell;
use uuid::Uuid;

static KIT: OnceCell<Kit> = OnceCell::const_new();

async fn kit() -> &'static Kit {
    KIT.get_or_init(|| async {
        // The simulator serves the text channel where the operator opened it.
        ferrum_kernel::env::set(HashMap::from([("FERRUM_TELECOM_SIMULATOR_OPEN".to_string(), Some("true".to_string()))]));
        let field_service =
            App { id: "field-service", packages: without_maps, register: ferrum_app_field_service::register, reports: ferrum_app_field_service::reports };
        let apps = [app!("erp", ferrum_app_erp), app!("telecom", ferrum_app_telecom), field_service];
        Kit::boot(&database("FERRUM_FIELD_SERVICE_TEST_DATABASE_URL"), &apps).await
    })
    .await
}

/// The firm on its own workspace with Telecom beside it; with `texts`, the simulator is the workspace's text channel.
async fn open(slug: &str, texts: bool) -> Shop {
    let kit = kit().await;
    let shop = Shop::open_in(kit, &["field_service", "telecom"], slug).await;
    if texts {
        let k = &kit.k;
        let a = &shop.admin;
        ferrum_app_telecom::maintenance(k, shop.ws.tenant).await.expect("Telecom's upkeep");
        ferrum_testkit::run_jobs(k).await;
        let text_on = || async { k.message_channels(a).await.unwrap().iter().any(|c| c["kind"] == "text" && c["enabled"] == true) };
        if !text_on().await {
            let account = shop.list(a, "TelecomAccount", json!({})).await.first().cloned().expect("Telecom's account");
            let screen = at_screen(k, a).await;
            k.run_action(&screen, "TelecomAccount", uid(&account), "connect_channels", json!({"kinds": "text"})).await.expect("connected");
            ferrum_testkit::run_jobs(k).await;
        }
        assert!(text_on().await, "the simulator serves the text channel");
    }
    shop
}

/// The administrator as at a screen (connecting a channel is a screen's step).
async fn at_screen(k: &Kernel, ctx: &Ctx) -> Ctx {
    use ferrum_kernel::zones::{Credential, Entry, Placed, Zones};
    let entry = Arc::new(Entry { zones: Arc::new(Zones::default()), placed: Placed::Nowhere, address: "10.1.2.3".into(), credential: Credential::Cookie });
    k.request_ctx_as(ctx.tenant, ctx.user, None, ctx.request_id.clone(), &entry, true).await.expect("at a screen")
}

/// `template/channel/state` of every send about `record` of `template` (all templates: empty), by channel.
async fn sends(shop: &Shop, record: Uuid, template: &str) -> Vec<String> {
    let mut tx = shop.k.db.tenant_tx(shop.ws.tenant).await.unwrap();
    let found: Vec<String> = sqlx::query_scalar(
        "select template || '/' || channel || '/' || state from message_send where tenant_id = $1 and record_id = $2 and ($3 = '' or template = $3) \
         order by template, channel, created_at",
    )
    .bind(shop.ws.tenant)
    .bind(record)
    .bind(template)
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    found
}

/// What a queued text says, held on the send until the channel has it.
async fn text_of(shop: &Shop, record: Uuid, template: &str) -> String {
    let mut tx = shop.k.db.tenant_tx(shop.ws.tenant).await.unwrap();
    let t: String = sqlx::query_scalar(
        "select pending->'message'->>'text' from message_send where tenant_id = $1 and record_id = $2 and template = $3 and channel = 'text'",
    )
    .bind(shop.ws.tenant)
    .bind(record)
    .bind(template)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    t
}

/// The HTML of the queued e-mail of `template` about `record` (an escaped slash read as one).
async fn mail_of(shop: &Shop, record: Uuid, template: &str) -> String {
    let mut tx = shop.k.db.tenant_tx(shop.ws.tenant).await.unwrap();
    let html: String = sqlx::query_scalar(
        "select o.payload->>'html' from message_send s join outbox o on o.tenant_id = s.tenant_id and o.topic = 'ferrum.mail' and o.payload->>'send' = s.id::text \
         where s.tenant_id = $1 and s.record_id = $2 and s.template = $3 and s.channel = 'email'",
    )
    .bind(shop.ws.tenant)
    .bind(record)
    .bind(template)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    html.replace("&#x2f;", "/")
}

/// Alice booked on `wo` from `start` for an hour; the appointment's id.
async fn book(shop: &Shop, wo: Uuid, start: chrono::DateTime<Utc>) -> Uuid {
    let booked = shop
        .act(&shop.dispatcher, "ServiceWorkOrder", wo, "schedule", json!({"technician": shop.alice.to_string(), "start": iso(start), "duration_minutes": 60}))
        .await;
    uid(&booked["id"])
}

/// A time a few hours from now, on a whole minute.
fn in_hours(h: i64) -> chrono::DateTime<Utc> {
    let t = Utc::now() + Duration::hours(h);
    t - Duration::seconds(t.timestamp() % 60)
}

async fn maintain(shop: &Shop) {
    ferrum_app_field_service::maintenance(&shop.k, shop.ws.tenant).await.expect("Field Service's upkeep");
}

#[test]
fn on_my_way_goes_by_text() {
    run(async {
        let shop = open("msg1", true).await;
        let wo = shop.job(json!({"contact_email": "pat@acme.test", "contact_phone": "+91 98200 12345"})).await;
        book(&shop, wo, at(1, 9, 0)).await;
        shop.act(&shop.dispatcher, "ServiceWorkOrder", wo, "dispatch", json!({})).await;
        let went = shop.act(&shop.alice_u, "ServiceWorkOrder", wo, "start_travel", json!({})).await;
        assert_eq!(went["customer_emailed"], json!(true));
        // The phone in `Reach`: without it there is no text row.
        assert_eq!(sends(&shop, wo, "field_service.on_the_way").await, ["field_service.on_the_way/email/queued", "field_service.on_the_way/text/queued"]);
        let no_phone = shop.job(json!({"contact_email": "sam@acme.test"})).await;
        book(&shop, no_phone, at(1, 12, 0)).await;
        shop.act(&shop.dispatcher, "ServiceWorkOrder", no_phone, "dispatch", json!({})).await;
        shop.act(&shop.alice_u, "ServiceWorkOrder", no_phone, "start_travel", json!({})).await;
        let queued: Vec<String> = sends(&shop, no_phone, "field_service.on_the_way").await.into_iter().filter(|s| s.ends_with("/queued")).collect();
        assert_eq!(queued, ["field_service.on_the_way/email/queued"], "no number, no text");
    });
}

#[test]
fn wording_is_a_template() {
    run(async {
        let shop = open("msg2", true).await;
        let read = shop.k.message_template(&shop.admin, "field_service.visit_scheduled").await.expect("the package's template");
        let mut def: MessageDef = serde_json::from_value(read["template"].clone()).unwrap();
        def.languages.get_mut("en").unwrap().text.as_mut().unwrap().text = "Visit {{ doc.number }} booked".into();
        shop.k.save_message_template(&shop.admin, &def).await.expect("the workspace's wording");
        let wo = shop.job(json!({"contact_phone": "+91 98200 12345"})).await;
        book(&shop, wo, at(1, 9, 0)).await;
        shop.act(&shop.dispatcher, "ServiceWorkOrder", wo, "dispatch", json!({})).await;
        let number = shop.get("ServiceWorkOrder", wo).await["number"].as_str().unwrap().to_string();
        // The Dispatched arm names the template: a sentence written in Rust would not take the workspace's wording.
        assert_eq!(text_of(&shop, wo, "field_service.visit_scheduled").await, format!("Visit {number} booked"));
    });
}

#[test]
fn a_reminder_goes_once_and_again_after_a_move() {
    run(async {
        let shop = open("msg3", false).await;
        shop.update(&shop.admin, "FieldServiceSettings", shop.settings, json!({"reminder_hours": 24})).await;
        let wo = shop.job(json!({"contact_email": "pat@acme.test"})).await;
        let start = in_hours(3);
        book(&shop, wo, start).await;
        maintain(&shop).await;
        maintain(&shop).await;
        // The re-check of reminder_sent_at under the lock: two runs, one reminder.
        assert_eq!(sends(&shop, wo, "field_service.visit_reminder").await, ["field_service.visit_reminder/email/queued"], "once");
        // The dispatcher moves the visit by an hour: its customer is reminded again (the reset in before_validate).
        book(&shop, wo, start + Duration::hours(1)).await;
        maintain(&shop).await;
        assert_eq!(sends(&shop, wo, "field_service.visit_reminder").await.len(), 2, "a moved visit is reminded again");
        let later = shop.job(json!({"contact_email": "kim@acme.test"})).await;
        book(&shop, later, in_hours(30)).await;
        maintain(&shop).await;
        assert!(sends(&shop, later, "field_service.visit_reminder").await.is_empty(), "30 hours ahead is outside the 24");
    });
}

#[test]
fn done_tells_the_customer_once() {
    run(async {
        let shop = open("msg4", false).await;
        let wo = shop.job(json!({"contact_email": "pat@acme.test"})).await;
        shop.on_site(wo, 9).await;
        let input = json!({"id": wo.to_string(), "params": {}});
        shop.invoke(&shop.alice_u, "field_service.service_work_order.complete", input.clone(), Some("done-1")).await.expect("completed");
        let again = shop.invoke(&shop.alice_u, "field_service.service_work_order.complete", input, Some("done-1")).await;
        assert!(again.is_ok(), "the same key answers the first: {again:?}");
        assert_eq!(sends(&shop, wo, "field_service.work_done").await, ["field_service.work_done/email/queued"]);
    });
}

#[test]
fn notify_customer_off_sends_nothing() {
    run(async {
        let shop = open("msg5", true).await;
        shop.update(&shop.admin, "FieldServiceSettings", shop.settings, json!({"notify_customer": false})).await;
        let wo = shop.job(json!({"contact_email": "pat@acme.test", "contact_phone": "+91 98200 12345"})).await;
        book(&shop, wo, in_hours(3)).await;
        shop.act(&shop.dispatcher, "ServiceWorkOrder", wo, "dispatch", json!({})).await;
        maintain(&shop).await;
        shop.act(&shop.alice_u, "ServiceWorkOrder", wo, "start_travel", json!({})).await;
        shop.act(&shop.alice_u, "ServiceWorkOrder", wo, "arrive", json!({})).await;
        shop.act(&shop.alice_u, "ServiceWorkOrder", wo, "complete", json!({})).await;
        maintain(&shop).await;
        // The notify_customer check in tell_customer.
        assert!(sends(&shop, wo, "").await.is_empty(), "{:?}", sends(&shop, wo, "").await);
    });
}

#[test]
fn a_customer_with_no_address_and_no_number_is_skipped() {
    run(async {
        let shop = open("msg6", false).await;
        let nowhere = uid(&shop.insert(&shop.admin, "Customer", json!({"customer_name": "Gamma Works"})).await);
        let wo = shop.job(json!({"customer": nowhere.to_string()})).await;
        book(&shop, wo, at(1, 9, 0)).await;
        let sent = shop.act(&shop.dispatcher, "ServiceWorkOrder", wo, "dispatch", json!({})).await;
        assert_eq!((sent["status"].clone(), sent["customer_emailed"].clone()), (json!("Dispatched"), json!(false)));
        let went = shop.act(&shop.alice_u, "ServiceWorkOrder", wo, "start_travel", json!({})).await;
        assert_eq!((went["status"].clone(), went["customer_emailed"].clone()), (json!("En Route"), json!(false)));
        assert!(sends(&shop, wo, "").await.is_empty());
    });
}

#[test]
fn a_request_is_acknowledged_tracked_and_declined_by_template() {
    run(async {
        let shop = open("msg7", false).await;
        shop.update(&shop.admin, "FieldServiceSettings", shop.settings, json!({"public_requests": true})).await;
        let site = shop.k.hooks.site("field_service").expect("the site is mounted").clone();
        let mut headers = Map::new();
        headers.insert("accept".into(), json!("application/json"));
        let form = json!({"subject": "Leak", "contact_name": "Zed", "contact_email": "zed@elsewhere.test"});
        let req = SiteRequest {
            tenant: shop.ws.tenant,
            user: None,
            method: "POST".into(),
            path: "/requests".into(),
            query: Map::new(),
            headers,
            body: form.to_string().into_bytes(),
            client_ip: "203.0.113.7".into(),
        };
        let filed = site.handle(&shop.k, req).await.expect("filed");
        assert_eq!(filed.status, 201);
        let made = shop.list(&shop.admin, "ServiceRequest", json!({"subject": "Leak"})).await;
        let request = uid(&made[0]);
        assert_eq!(sends(&shop, request, "field_service.request_received").await, ["field_service.request_received/email/queued"]);
        let link = shop.act(&shop.dispatcher, "ServiceRequest", request, "tracking_link", json!({"send": true})).await;
        assert_eq!(link["emailed"], json!(true));
        assert_eq!(sends(&shop, request, "field_service.request_tracking").await, ["field_service.request_tracking/email/queued"]);
        let rejected = shop.act(&shop.dispatcher, "ServiceRequest", request, "reject", json!({"reason": "<b>no</b>"})).await;
        assert_eq!(rejected["customer_emailed"], json!(true));
        // The template reads the stored reason, and the platform escapes what a person typed.
        let html = mail_of(&shop, request, "field_service.request_rejected").await;
        assert!(html.contains("&lt;b&gt;no&lt;/b&gt;") && !html.contains("<b>no"), "{html}");
    });
}
