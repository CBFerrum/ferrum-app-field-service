//! Service levels on working hours, holds and the early warning (`FERRUM_FIELD_SERVICE_TEST_DATABASE_URL`, emptied
//! first; each test its own workspace).

mod common;
use chrono::{DateTime, Duration, Utc};
use common::*;
use serde_json::{Value, json};
use uuid::Uuid;

/// A business calendar made as an administrator makes one (Admin, Calendars): `hours` per weekday, in London.
async fn calendar(shop: &Shop, name: &str, weekends: &[&str], hours: Value) {
    let mut tx = shop.k.db.tenant_tx(shop.ws.tenant).await.unwrap();
    sqlx::query("insert into logic_calendar (tenant_id, name, zone, weekends, holidays, hours) values ($1, $2, 'Europe/London', $3, '{}', $4)")
        .bind(shop.ws.tenant)
        .bind(name)
        .bind(weekends.iter().map(|w| w.to_string()).collect::<Vec<_>>())
        .bind(Some(hours).filter(|h| !h.is_null()))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

fn office() -> Value {
    let day = json!([["09:00", "17:00"]]);
    json!({"mon": day, "tue": day, "wed": day, "thu": day, "fri": day})
}

fn ts(v: &Value) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(v.as_str().unwrap_or_else(|| panic!("not a time: {v}"))).unwrap().with_timezone(&Utc)
}

/// A High job (four hours to respond) reported `hours_ago`.
async fn high(shop: &Shop, hours_ago: i64) -> Uuid {
    shop.job(json!({"priority": "High", "reported_at": iso(Utc::now() - Duration::hours(hours_ago))})).await
}

fn hold_params() -> Value {
    json!({"reason": "Waiting for Customer", "note": "Nobody home"})
}

#[test]
fn a_named_calendar_must_exist() {
    run(async {
        let shop = Shop::open("sla1").await;
        refused(shop.try_update(&shop.manager, "FieldServiceSettings", shop.settings, json!({"sla_calendar": "nope"})).await, "invalid", "sla_calendar");
        let contract = json!({"company": shop.company.to_string(), "customer": shop.acme.to_string(), "start_date": today().to_string(),
                              "end_date": (today() + Duration::days(30)).to_string(), "sla_calendar": "nope"});
        refused(shop.try_insert(&shop.manager, "ServiceContract", contract).await, "invalid", "sla_calendar");
        calendar(&shop, "office", &["sat", "sun"], office()).await;
        shop.update(&shop.manager, "FieldServiceSettings", shop.settings, json!({"sla_calendar": "office"})).await;
    });
}

#[test]
fn the_contracts_calendar_wins() {
    run(async {
        let shop = Shop::open("sla2").await;
        calendar(&shop, "always", &[], Value::Null).await;
        calendar(&shop, "office", &["sat", "sun"], office()).await;
        shop.update(&shop.manager, "FieldServiceSettings", shop.settings, json!({"sla_calendar": "always"})).await;
        let c = shop
            .insert(
                &shop.manager,
                "ServiceContract",
                json!({"company": shop.company.to_string(), "customer": shop.acme.to_string(), "start_date": (today() - Duration::days(1)).to_string(),
                       "end_date": (today() + Duration::days(300)).to_string(), "sla_response_hours": "3", "sla_resolution_hours": "12", "sla_calendar": "office"}),
            )
            .await;
        shop.k.submit(&shop.manager, "ServiceContract", uid(&c), None).await.expect("active");
        let covered = shop.job(json!({})).await;
        assert_eq!(shop.get("ServiceWorkOrder", covered).await["sla_calendar"], json!("office"));
        let other = shop.job(json!({"customer": shop.beta.to_string()})).await;
        assert_eq!(shop.get("ServiceWorkOrder", other).await["sla_calendar"], json!("always"));
    });
}

#[test]
fn hold_and_resume_move_the_clock_once() {
    run(async {
        let shop = Shop::open("sla3").await;
        let wo = high(&shop, 3).await;
        let before = shop.get("ServiceWorkOrder", wo).await;
        let held = shop.act(&shop.dispatcher, "ServiceWorkOrder", wo, "hold", hold_params()).await;
        assert_eq!((held["on_hold"].clone(), held["sla_status"].clone()), (json!(true), json!("Paused")));
        refused(shop.try_act(&shop.dispatcher, "ServiceWorkOrder", wo, "hold", hold_params()).await, "invalid", "not available");
        // The hold began two hours ago.
        shop.exec("update e_service_work_order__holds set from_time = now() - interval '2 hours' where tenant_id = $1 and parent_id = $2", wo).await;
        let resumed = shop.act(&shop.dispatcher, "ServiceWorkOrder", wo, "resume", json!({})).await;
        assert_eq!(resumed["on_hold"], json!(false));
        let moved = ts(&resumed["response_due"]) - ts(&before["response_due"]);
        assert!(moved >= Duration::hours(2) && moved < Duration::hours(2) + Duration::minutes(2), "moved by the hold: {moved}");
        let w = shop.get("ServiceWorkOrder", wo).await;
        assert_eq!((w["holds"].as_array().unwrap().len(), w["sla_status"].clone()), (1, json!("On Track")));
        assert!(w["holds"][0]["to_time"].is_string() && w["holds"][0]["held_by"] == json!(format!("dispatch@{}.test", shop.slug)));
        refused(shop.try_act(&shop.dispatcher, "ServiceWorkOrder", wo, "resume", json!({})).await, "invalid", "not available");
    });
}

#[test]
fn hold_repeats_under_one_key() {
    run(async {
        let shop = Shop::open("sla4").await;
        let wo = high(&shop, 1).await;
        let hold = || shop.invoke(&shop.dispatcher, "field_service.service_work_order.hold", json!({"id": wo, "params": hold_params()}), Some("h1"));
        let first = hold().await.expect("held");
        let second = hold().await.expect("the same answer");
        assert!(!first.repeated && second.repeated);
        assert_eq!(shop.get("ServiceWorkOrder", wo).await["holds"].as_array().unwrap().len(), 1);
    });
}

#[test]
fn a_technician_cannot_hold() {
    run(async {
        let shop = Shop::open("sla5").await;
        let wo = high(&shop, 1).await;
        shop.act(&shop.dispatcher, "ServiceWorkOrder", wo, "schedule", json!({"technician": shop.alice.to_string(), "start": iso(at(1, 9, 0))})).await;
        refused(shop.try_act(&shop.alice_u, "ServiceWorkOrder", wo, "hold", hold_params()).await, "forbidden", "");
        assert_eq!(shop.get("ServiceWorkOrder", wo).await["on_hold"], json!(false));
    });
}

#[test]
fn upkeep_leaves_a_paused_job_alone() {
    run(async {
        let shop = Shop::open("sla6").await;
        let wo = high(&shop, 3).await;
        shop.act(&shop.dispatcher, "ServiceWorkOrder", wo, "hold", hold_params()).await;
        // Ten hours pass on hold: the old deadlines are long gone.
        shop.exec(
            "update e_service_work_order set reported_at = reported_at - interval '10 hours', sla_start = sla_start - interval '10 hours', \
             response_due = response_due - interval '10 hours', resolution_due = resolution_due - interval '10 hours' where tenant_id = $1 and id = $2",
            wo,
        )
        .await;
        ferrum_app_field_service::maintenance(&shop.k, shop.ws.tenant).await.expect("upkeep");
        let w = shop.get("ServiceWorkOrder", wo).await;
        assert_eq!((w["sla_status"].clone(), w["response_breached"].clone()), (json!("Paused"), json!(false)));
    });
}

#[test]
fn completing_ends_the_hold() {
    run(async {
        let shop = Shop::open("sla7").await;
        let wo = high(&shop, 3).await;
        shop.act(&shop.dispatcher, "ServiceWorkOrder", wo, "schedule", json!({"technician": shop.alice.to_string(), "start": iso(at(1, 9, 0))})).await;
        shop.act(&shop.dispatcher, "ServiceWorkOrder", wo, "dispatch", json!({})).await;
        shop.act(&shop.dispatcher, "ServiceWorkOrder", wo, "hold", hold_params()).await;
        shop.exec("update e_service_work_order__holds set from_time = now() - interval '2 hours' where tenant_id = $1 and parent_id = $2", wo).await;
        shop.act(&shop.alice_u, "ServiceWorkOrder", wo, "arrive", json!({})).await;
        let w = shop.get("ServiceWorkOrder", wo).await;
        assert_eq!((w["on_hold"].clone(), w["holds"][0]["to_time"].is_string()), (json!(false), true), "arriving ends the hold");
        shop.act(&shop.alice_u, "ServiceWorkOrder", wo, "complete", json!({})).await;
        let w = shop.get("ServiceWorkOrder", wo).await;
        let counted = ts(&w["response_due"]) - ts(&w["sla_start"]);
        assert!(counted >= Duration::hours(6) && counted < Duration::hours(6) + Duration::minutes(2), "four hours and the hold: {counted}");
        assert_eq!((w["response_breached"].clone(), w["sla_status"].clone()), (json!(false), json!("Met")));
    });
}

#[test]
fn the_warning_is_made_once_and_tells_the_maker() {
    run(async {
        let shop = Shop::open("sla8").await;
        ferrum_app_field_service::maintenance(&shop.k, shop.ws.tenant).await.expect("upkeep");
        let made = "select count(*) from automation where tenant_id = $1 and name = 'Field Service: service level at risk' and $2::uuid is not null";
        assert_eq!(shop.count(made, shop.settings).await, 1);
        let wo = high(&shop, 0).await;
        assert_eq!(shop.get("ServiceWorkOrder", wo).await["sla_status"], json!("On Track"));
        // Three and a half hours of four pass: upkeep finds it at risk.
        shop.exec(
            "update e_service_work_order set reported_at = reported_at - interval '210 minutes', sla_start = sla_start - interval '210 minutes', \
             response_due = response_due - interval '210 minutes', resolution_due = resolution_due - interval '210 minutes' where tenant_id = $1 and id = $2",
            wo,
        )
        .await;
        ferrum_app_field_service::maintenance(&shop.k, shop.ws.tenant).await.expect("upkeep");
        assert_eq!(shop.get("ServiceWorkOrder", wo).await["sla_status"], json!("At Risk"));
        shop.ws.drain().await;
        let told = "select count(*) from notification where tenant_id = $1 and user_id = $2 and title like 'Service level at risk on %'";
        assert_eq!(shop.count(told, shop.dispatcher.user).await, 1, "the maker is told");
        shop.update(&shop.dispatcher, "ServiceWorkOrder", wo, json!({"description": "Still cold"})).await;
        shop.ws.drain().await;
        assert_eq!(shop.count(told, shop.dispatcher.user).await, 1, "once");
        shop.exec("delete from automation where tenant_id = $1 and name = 'Field Service: service level at risk' and $2::uuid is not null", wo).await;
        ferrum_app_field_service::maintenance(&shop.k, shop.ws.tenant).await.expect("upkeep");
        assert_eq!(shop.count(made, wo).await, 0, "a deleted automation stays deleted");
    });
}

#[test]
fn upkeeps_event_says_what_changed() {
    run(async {
        let shop = Shop::open("sla9").await;
        let wo = high(&shop, 0).await;
        shop.exec(
            "update e_service_work_order set reported_at = reported_at - interval '210 minutes', sla_start = sla_start - interval '210 minutes', \
             response_due = response_due - interval '210 minutes', resolution_due = resolution_due - interval '210 minutes' where tenant_id = $1 and id = $2",
            wo,
        )
        .await;
        ferrum_app_field_service::maintenance(&shop.k, shop.ws.tenant).await.expect("upkeep");
        let mut tx = shop.k.db.tenant_tx(shop.ws.tenant).await.unwrap();
        let was: Option<String> = sqlx::query_scalar(
            "select payload->'was'->>'sla_status' from outbox where tenant_id = $1 and record_id = $2 and topic = 'ServiceWorkOrder.updated' \
             and payload->'actor' = 'null'::jsonb order by id desc limit 1",
        )
        .bind(shop.ws.tenant)
        .bind(wo)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(was.as_deref(), Some("On Track"));
    });
}

#[test]
fn hold_and_resume_say_what_done_means() {
    run(async {
        let shop = Shop::open("sla10").await;
        for id in ["field_service.service_work_order.hold", "field_service.service_work_order.resume"] {
            let c = shop.k.capability(&shop.admin, id).unwrap_or_else(|e| panic!("{id}: {e:?}"));
            assert!(c.completion.contains("hold"), "{id}: {}", c.completion);
        }
    });
}
